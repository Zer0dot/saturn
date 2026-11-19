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
    pub fn width(self) -> f64 {
        if self.collapsed {
            58.
        } else {
            self.expanded_width.clamp(260., 480.)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq)]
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
    /// Agents in a circular wait (`work_graph::WorkGraph::stuck_agents`), listed under Needs you.
    pub stuck_agents: Vec<String>,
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
    /// Stuck agents that resolve to a rail row, in the given order.
    pub fn stuck_rows(&self) -> Vec<&AgentRow> {
        resolve_rows(&self.agents, &self.stuck_agents, usize::MAX)
    }
    /// Pending requests plus stuck agents: the Needs you header count.
    pub fn needs_you_count(&self) -> usize {
        needs_you_total(&self.needs_you) + self.stuck_rows().len()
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
            stuck_agents: Vec::new(),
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
/// Pure geometry contract, mirrored by scoped CSS. `wide_loadout` is adapter layout state.
pub fn content_bounds(viewport: f64, sidebar: f64, wide_loadout: bool) -> (f64, f64) {
    content_bounds_with_drawer(
        viewport,
        sidebar,
        if wide_loadout { Some(410.) } else { None },
    )
}

pub fn content_bounds_with_drawer(
    viewport: f64,
    sidebar: f64,
    configured_width: Option<f64>,
) -> (f64, f64) {
    let drawer = if viewport > 1120. {
        configured_width
            .map(|width| width.clamp(340., 620.).min(viewport))
            .unwrap_or(0.)
    } else {
        0.
    };
    let safe_left = if viewport < 900. { 58. } else { sidebar } + 24.;
    let safe_right = viewport - drawer - 24.;
    let width = 700_f64.min((safe_right - safe_left).max(0.));
    let preferred = (viewport - width) / 2.;
    let latest = (safe_right - width).max(safe_left);
    (preferred.clamp(safe_left, latest), width)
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
        assert_eq!(state.width(), 58.);
        let reopened = state.dragged(208.);
        assert!(!reopened.collapsed && reopened.dragging);
        assert_eq!(reopened.width(), 260.);
        assert_eq!(reopened.dragged(600.).width(), 480.);
        assert_eq!(reopened.dragged(322.).width(), 322.);
    }
    #[test]
    fn stationary_wide_column_makes_only_necessary_room_when_constrained() {
        for viewport in [1440., 1400., 1167., 1024., 900.] {
            for width in [58., 200., 260., 322., 480.] {
                let (left, content) = content_bounds(viewport, width, false);
                assert!(left >= width + 24.);
                assert!(left + content <= viewport - 24.);
            }
        }
        assert_eq!(content_bounds(1440., 322., false), (370., 700.));
        assert_eq!(content_bounds(1440., 58., false), (370., 700.));
        assert_eq!(content_bounds(1167., 322., false), (346., 700.));
        assert_eq!(content_bounds(1167., 58., false), (233.5, 700.));
        assert_eq!(content_bounds(1024., 322., false), (346., 654.));
    }
    #[test]
    fn wide_loadout_clamps_only_when_the_viewport_center_cannot_fit() {
        for viewport in [1440., 1600., 1800.] {
            for sidebar in [58., 260., 280., 322., 480.] {
                let (left, width) = content_bounds(viewport, sidebar, true);
                assert!(left >= sidebar + 24.);
                assert!(left + width <= viewport - 410. - 24.);
                assert_eq!(width, 700_f64.min(viewport - 410. - sidebar - 48.));
                let centered = (viewport - 700.) / 2.;
                if centered >= sidebar + 24. && centered + 700. <= viewport - 434. {
                    assert_eq!((left, width), content_bounds(viewport, sidebar, false));
                }
            }
        }
        assert_eq!(content_bounds(1600., 280., true), (450., 700.));
        assert_eq!(content_bounds(1800., 280., true), (550., 700.));
        assert_eq!(content_bounds(1440., 280., true), (306., 700.));
        assert_eq!(content_bounds(1440., 480., true), (504., 502.));
        assert_eq!(
            content_bounds(1120., 280., true),
            content_bounds(1120., 280., false)
        );
        assert_eq!(
            content_bounds(390., 280., true),
            content_bounds(390., 280., false)
        );
    }
    #[test]
    fn compact_content_reserves_rail_not_open_overlay() {
        for viewport in [320., 390., 899.] {
            let (left, width) = content_bounds(viewport, 322., false);
            assert!(left >= 82.);
            assert!(left + width <= viewport - 24.);
            assert!(width >= 214.);
            assert_eq!(content_bounds(viewport, 58., false), (left, width));
        }
        assert_eq!(content_bounds(900., 322., false), (346., 530.));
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
            58.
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
    fn stuck_agents_join_the_needs_you_count_only_when_on_the_rail() {
        let model = NavigationModel {
            agents: vec![row("a"), row("b")],
            needs_you: vec![NeedsYouRow {
                agent_id: "a".into(),
                agent_name: "A".into(),
                pending_requests: 2,
                oldest_request_id: "q".into(),
                safe_preview: String::new(),
            }],
            stuck_agents: vec!["b".into(), "gone".into(), "a".into()],
            ..NavigationModel::default()
        };
        let stuck: Vec<_> = model.stuck_rows().iter().map(|r| r.id.as_str()).collect();
        assert_eq!(stuck, ["b", "a"]);
        assert_eq!(model.needs_you_count(), 4);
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
    #[test]
    fn resizable_inspector_uses_actual_width_and_only_clamps_the_stationary_column_when_needed() {
        assert_eq!(
            content_bounds_with_drawer(1120., 280., Some(527.)),
            content_bounds(1120., 280., false)
        );
        assert_ne!(
            content_bounds_with_drawer(1121., 280., Some(527.)),
            content_bounds(1121., 280., false)
        );
        for viewport in [1440., 1600., 1800., 2000.] {
            for drawer in [340., 410., 525., 527., 620.] {
                let (left, width) = content_bounds_with_drawer(viewport, 280., Some(drawer));
                assert!(left >= 304.);
                assert!(left + width <= viewport - drawer - 24.);
                let centered = (viewport - 700.) / 2.;
                if centered >= 304. && centered + 700. <= viewport - drawer - 24. {
                    assert_eq!(left, centered);
                }
            }
        }
    }
}
