use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AgentStatus {
    #[default]
    Idle,
    Executing,
    Reconnecting,
    Errored,
    Terminated,
}

impl AgentStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Executing => "executing",
            Self::Reconnecting => "reconnecting",
            Self::Errored => "errored",
            Self::Terminated => "terminated",
        }
    }
}

/// Topology only; physical state lives in `NodePositions` (models/position.rs).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentNode {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: AgentStatus,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
    /// Ephemeral-fork target agent id (whose history it inherited); `None` for
    /// persistent agents. Forks orbit their parent, excluded from force sim.
    pub ephemeral_parent_id: Option<String>,

    pub prompt_addendum: Option<String>,
    /// Per-agent model override; `None` = use default tier model.
    pub model: Option<String>,
    /// Explicit symbolic tier, independent of concrete/operator model pins.
    pub model_tier: Option<String>,
    /// Legacy picker intent; unrelated saves must never echo a stale binding.
    pub model_binding_edited: bool,
    /// Per-agent reasoning effort override; `None` = inherit global default.
    pub reasoning_effort: Option<String>,
    /// Skill-scout fork model (tier keyword or model id); `None` = canvas default.
    pub skill_scout_model: Option<String>,
    /// Skill-scout fork effort; `None` = inherit this agent's effort.
    pub skill_scout_reasoning_effort: Option<String>,

    pub inbox_count: u32,
    pub compacting: bool,
    /// History size reported when compaction began; cleared with `compacting`.
    pub compaction_tokens: Option<u64>,
    pub interrupted: bool,

    /// Set when `status == Errored`: raw error text from Saturn. Cleared
    /// atomically on `/retry`; mirrored client-side in `handle_status_changed`.
    pub error_message: Option<String>,

    /// Cropped profile-picture upload path; serve via `GET /files/{basename}`.
    pub avatar_path: Option<String>,

    /// True once model/effort/scout are hydrated (`GET /agents/{id}` or our own
    /// create). Saves omit those fields until then, or a rename would clear
    /// server-side overrides the graph/SSE payloads never carried.
    pub config_loaded: bool,

    /// Epoch-ms when a greyed-out terminated node is swept off the canvas;
    /// `None` = keep. Restore clears it; re-termination overwrites it.
    pub removal_deadline: Option<f64>,
}

impl AgentNode {
    /// Drop the compaction ring and its token count together.
    pub fn clear_compaction(&mut self) {
        self.compacting = false;
        self.compaction_tokens = None;
    }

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
            model_tier: None,
            model_binding_edited: false,
            reasoning_effort: None,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            inbox_count: 0,
            compacting: false,
            compaction_tokens: None,
            interrupted: false,
            error_message: None,
            avatar_path: None,
            config_loaded: false,
            removal_deadline: None,
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral_parent_id.is_some()
    }
}
