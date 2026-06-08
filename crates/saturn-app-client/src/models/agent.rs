use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AgentStatus {
    #[default]
    Idle,
    Executing,
    Errored,
    Terminated,
}

impl AgentStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Executing => "executing",
            Self::Errored => "errored",
            Self::Terminated => "terminated",
        }
    }
}

/// Agent topology. Physical state (x, y, vx, vy, pinned, mass) lives in
/// `NodePositions` under its own signal — see `models/position.rs`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentNode {
    // Data from API
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: AgentStatus,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
    /// Set on ephemeral forks — points at the persistent target agent whose
    /// history this fork inherited. `None` for persistent agents. Forks orbit
    /// their parent and are excluded from the force sim.
    pub ephemeral_parent_id: Option<String>,

    // Config
    pub prompt_addendum: Option<String>,
    /// Per-agent model override. `None` = use the default tier model from Saturn config.
    pub model: Option<String>,
    /// Per-agent reasoning effort override. `None` = inherit the global default.
    pub reasoning_effort: Option<String>,

    // UI
    pub inbox_count: u32,
    pub compacting: bool,
    pub interrupted: bool,

    /// Populated when `status == Errored`. Raw `Display` rendering of the
    /// genai error Saturn surfaced. Cleared atomically by Saturn when status
    /// transitions out of errored (via `/retry`); mirrored client-side in
    /// `handle_status_changed`.
    pub error_message: Option<String>,
}

impl AgentNode {
    pub fn new(
        id: String,
        title: String,
        role: Option<String>,
        parent_id: Option<String>,
        ephemeral_parent_id: Option<String>,
    ) -> Self {
        Self {
            id,
            title,
            role,
            status: AgentStatus::default(),
            workstream: None,
            parent_id,
            ephemeral_parent_id,
            prompt_addendum: None,
            model: None,
            reasoning_effort: None,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
            error_message: None,
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral_parent_id.is_some()
    }
}
