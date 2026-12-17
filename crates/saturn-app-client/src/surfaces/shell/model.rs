//! Display state and layout math only. No runtime, storage or permission inference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartPhase {
    #[default]
    Start,
    Transitioning,
    Chat,
}
impl StartPhase {
    pub fn class(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Transitioning => "transitioning",
            Self::Chat => "chat",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SidebarState {
    pub expanded_width: f64,
    pub collapsed: bool,
    /// While true the same pointer gesture can cross the rail threshold and return.
    pub dragging: bool,
}
impl Default for SidebarState {
    fn default() -> Self {
        Self {
            expanded_width: 280.,
            collapsed: false,
            dragging: false,
        }
    }
}
impl SidebarState {
    pub const RAIL_WIDTH: i32 = 46;

    pub(super) fn open_width(self) -> f64 {
        self.expanded_width.clamp(260., 480.)
    }

    pub fn width(self) -> f64 {
        if self.collapsed {
            f64::from(Self::RAIL_WIDTH)
        } else {
            self.open_width()
        }
    }
    pub fn dragged(self, client_x: f64) -> Self {
        Self {
            expanded_width: if client_x < 208. {
                260.
            } else {
                client_x.clamp(260., 480.)
            },
            collapsed: client_x < 208.,
            dragging: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AgentStatus {
    Idle,
    Working,
    Reconnecting,
    Error,
    /// Only supply this when an adapter has an actual per-agent paused state.
    Paused,
}
impl AgentStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Reconnecting => "Reconnecting",
            Self::Error => "Error",
            Self::Paused => "Paused",
        }
    }
    pub fn class(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Reconnecting => "reconnecting",
            Self::Error => "error",
            Self::Paused => "paused",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AvatarShape {
    Circle,
    Rounded,
    Diamond,
}
impl AvatarShape {
    pub fn class(self) -> &'static str {
        match self {
            Self::Circle => "circle",
            Self::Rounded => "rounded",
            Self::Diamond => "diamond",
        }
    }
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub role: String,
    pub initial: String,
    pub avatar_src: Option<String>,
    pub shape: AvatarShape,
    pub depth: u8,
    pub status: AgentStatus,
    pub stale: bool,
    pub favorite: bool,
}
/// Already filtered to requests the signed-in person can answer. A batch is one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeedsYouRow {
    pub agent_id: String,
    pub agent_name: String,
    pub pending_requests: usize,
    pub oldest_request_id: String,
    pub safe_preview: String,
}
pub fn needs_you_total(rows: &[NeedsYouRow]) -> usize {
    rows.iter().map(|row| row.pending_requests).sum()
}
/// Rows the rail's Recent section shows.
pub const RECENT_VISIBLE: usize = 5;
#[derive(Clone, Debug, PartialEq)]
pub struct NavigationModel {
    pub agent_menu: Option<AgentMenuModel>,
    pub can_manage_agents: bool,
    pub user_name: String,
    pub agents: Vec<AgentRow>,
    pub needs_you: Vec<NeedsYouRow>,
    pub selected_agent: Option<String>,
    pub needs_open: bool,
    pub favorites_open: bool,
    pub recent_open: bool,
    pub swarm_open: bool,
    pub launcher_open: bool,
    pub launcher_query: String,
    pub launcher_create: bool,
    pub launcher_pending: bool,
    pub launcher_error: Option<String>,
    /// Launcher history (selection-ordered); unrelated to the rail's Recent.
    pub recent_agents: Vec<String>,
    /// Agents by the user's last send, newest first. Selection never reorders it.
    pub recent_sent: Vec<String>,
}
impl NavigationModel {
    /// An eligible question already links to this agent. Keep that shortcut
    /// until answered, then show the error if the agent still needs help.
    pub fn needs_you_errors(&self) -> Vec<&AgentRow> {
        self.agents
            .iter()
            .filter(|agent| {
                agent.status == AgentStatus::Error
                    && !agent.id.starts_with("local-")
                    && !self
                        .needs_you
                        .iter()
                        .any(|row| row.pending_requests > 0 && row.agent_id == agent.id)
            })
            .collect()
    }

    /// Up to [`RECENT_VISIBLE`] agents the user last sent to that are still on the rail.
    pub fn recent_rows(&self) -> Vec<&AgentRow> {
        resolve_rows(&self.agents, &self.recent_sent, RECENT_VISIBLE)
    }
}
fn resolve_rows<'a>(agents: &'a [AgentRow], ids: &[String], limit: usize) -> Vec<&'a AgentRow> {
    let mut seen = std::collections::HashSet::new();
    ids.iter()
        .filter(|id| seen.insert(id.as_str()))
        .filter_map(|id| agents.iter().find(|agent| &agent.id == id))
        .take(limit)
        .collect()
}
impl Default for NavigationModel {
    fn default() -> Self {
        Self {
            agent_menu: None,
            can_manage_agents: false,
            user_name: String::new(),
            agents: Vec::new(),
            needs_you: Vec::new(),
            selected_agent: None,
            needs_open: false,
            favorites_open: true,
            recent_open: true,
            swarm_open: false,
            launcher_open: false,
            launcher_query: String::new(),
            launcher_create: false,
            launcher_pending: false,
            launcher_error: None,
            recent_agents: Vec::new(),
            recent_sent: Vec::new(),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub loadout: bool,
    pub ask: bool,
    pub stop: bool,
    pub resume: bool,
    pub duplicate: bool,
    pub delete: bool,
    pub retry: bool,
    pub favorite: bool,
    pub avatar: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderModel {
    pub agent: AgentRow,
    pub capabilities: AgentCapabilities,
    pub menu_open: bool,
    pub busy: bool,
    pub error: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct AgentMenuModel {
    pub header: HeaderModel,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentAction {
    Avatar,
    Loadout,
    Ask,
    Stop,
    Resume,
    Duplicate,
    Delete,
    Retry,
    ToggleFavorite,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ShellIntent {
    OpenAgentMenu {
        agent_id: String,
        x: f64,
        y: f64,
    },
    CloseAgentMenu,
    ManageAgents,
    NewChat,
    Files,
    FilesGoToMessage {
        agent_id: String,
        filename: String,
        mime_type: String,
        created_at: f64,
    },
    CreateAgent,
    CreateAgentNamed(String),
    SelectAgent(String),
    OpenRequest {
        agent_id: String,
        request_id: String,
    },
    ToggleSidebar,
    SidebarChanged(SidebarState),
    ToggleNeeds,
    ToggleFavorites,
    ToggleRecent,
    ToggleSwarm,
    ToggleLauncher,
    LauncherQuery(String),
    ToggleAgentMenu,
    AgentAction {
        agent_id: String,
        action: AgentAction,
    },
    CloseLoadout,
    Settings,
}
impl ShellIntent {
    /// A narrow navigation choice returns to the content; disclosure/rail actions don't.
    pub fn closes_compact_navigation(&self) -> bool {
        matches!(
            self,
            Self::NewChat
                | Self::CreateAgentNamed(_)
                | Self::ManageAgents
                | Self::Files
                | Self::FilesGoToMessage { .. }
                | Self::SelectAgent(_)
                | Self::OpenRequest { .. }
                | Self::Settings
        )
    }
    /// An agent pick swaps the content at once, so the overlay snaps shut
    /// with it instead of wiping sideways across the new agent.
    pub fn closes_compact_navigation_instantly(&self) -> bool {
        matches!(self, Self::SelectAgent(_) | Self::CreateAgentNamed(_))
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartOperation {
    #[default]
    Ready,
    Creating,
    CreateFailed,
    Sending,
    SendFailed,
}
impl StartOperation {
    pub fn message(self) -> &'static str {
        match self {
            Self::Ready => "",
            Self::Creating => "Creating agent…",
            Self::CreateFailed => "Could not create agent. Draft kept.",
            Self::Sending => "Sending…",
            Self::SendFailed => "Message not sent. Agent kept.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn favorites_default_open_without_changing_other_navigation_defaults() {
        let model = NavigationModel::default();
        assert!(model.favorites_open && model.recent_open);
        assert!(
            model.user_name.is_empty() && model.agents.is_empty() && model.needs_you.is_empty()
        );
        assert!(model.selected_agent.is_none());
        assert!(!model.needs_open && !model.swarm_open && !model.launcher_open);
        assert!(model.launcher_query.is_empty());
        assert!(!ShellIntent::ToggleFavorites.closes_compact_navigation());
    }
    #[test]
    fn held_drag_reverses_at_exact_threshold_without_losing_the_gesture() {
        let state = SidebarState::default().dragged(207.);
        assert!(state.collapsed && state.dragging);
        assert_eq!(state.width(), 46.);
        let reopened = state.dragged(208.);
        assert!(!reopened.collapsed && reopened.dragging);
        assert_eq!(reopened.width(), 260.);
        assert_eq!(reopened.dragged(600.).width(), 480.);
        assert_eq!(reopened.dragged(322.).width(), 322.);
    }
    #[test]
    fn desktop_sidebar_keeps_its_width_until_collapsed() {
        let desktop = SidebarState {
            expanded_width: 480.,
            collapsed: false,
            dragging: true,
        };
        assert_eq!(desktop.width(), 480.);
        assert_eq!(
            SidebarState {
                collapsed: true,
                ..desktop
            }
            .width(),
            46.
        );
        assert!(ShellIntent::SelectAgent("atlas".into()).closes_compact_navigation());
        assert!(ShellIntent::NewChat.closes_compact_navigation());
        assert!(
            ShellIntent::CreateAgentNamed("Orchid".into()).closes_compact_navigation_instantly()
        );
        assert!(!ShellIntent::ToggleSidebar.closes_compact_navigation());
    }
    fn row(id: &str) -> AgentRow {
        AgentRow {
            id: id.into(),
            name: id.to_uppercase(),
            role: String::new(),
            initial: id[..1].to_uppercase(),
            avatar_src: None,
            shape: AvatarShape::Circle,
            depth: 0,
            status: AgentStatus::Idle,
            stale: false,
            favorite: false,
        }
    }
    #[test]
    fn recent_keeps_send_order_skips_unknown_and_caps_at_five() {
        let model = NavigationModel {
            agents: ["a", "b", "c", "d", "e", "f", "g"].map(row).to_vec(),
            recent_sent: ["g", "x", "a", "g", "b", "c", "d", "e", "f"]
                .map(String::from)
                .to_vec(),
            selected_agent: Some("f".into()),
            ..NavigationModel::default()
        };
        let recent: Vec<_> = model.recent_rows().iter().map(|r| r.id.as_str()).collect();
        assert_eq!(recent, ["g", "a", "b", "c", "d"]);
    }
    #[test]
    fn needs_you_sums_requests_and_opens_agent_request_not_generic_dialog() {
        let rows = vec![NeedsYouRow {
            agent_id: "atlas".into(),
            agent_name: "Atlas".into(),
            pending_requests: 3,
            oldest_request_id: "first".into(),
            safe_preview: "Choose source".into(),
        }];
        assert_eq!(needs_you_total(&rows), 3);
        let intent = ShellIntent::OpenRequest {
            agent_id: rows[0].agent_id.clone(),
            request_id: rows[0].oldest_request_id.clone(),
        };
        assert_eq!(
            intent,
            ShellIntent::OpenRequest {
                agent_id: "atlas".into(),
                request_id: "first".into()
            }
        );
    }
}
