use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AgentStatus {
    #[default]
    Idle,
    Executing,
    Terminated,
}

impl AgentStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Executing => "executing",
            Self::Terminated => "terminated",
        }
    }
}


#[derive(Debug, Clone, PartialEq)]
pub struct AgentNode {
    // Data from API
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: AgentStatus,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,

    // Layout (force sim)
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub mass: f64,
    pub pinned: bool,

    // Config
    pub prompt_addendum: Option<String>,
    /// Per-agent model override. `None` = use the default tier model from AMS config.
    pub model: Option<String>,

    // UI
    pub inbox_count: u32,
    pub compacting: bool,
    pub interrupted: bool,
}

impl AgentNode {
    pub fn new(id: String, title: String, role: Option<String>, parent_id: Option<String>) -> Self {
        Self {
            id,
            title,
            role,
            status: AgentStatus::default(),
            workstream: None,
            parent_id,
            prompt_addendum: None,
            model: None,
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            mass: 1.0,
            pinned: false,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
        }
    }

    pub fn is_user_node(&self) -> bool {
        self.id == "user"
    }
}
