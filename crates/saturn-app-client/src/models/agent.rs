use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    #[default]
    Idle,
    Executing,
    Reconnecting,
    Errored,
    Terminated,
}

impl AgentStatus {
    /// Unknown wire states read as Idle.
    pub fn from_wire(status: &str) -> Self {
        match status {
            "executing" => Self::Executing,
            "reconnecting" => Self::Reconnecting,
            "errored" => Self::Errored,
            "terminated" => Self::Terminated,
            _ => Self::Idle,
        }
    }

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
#[derive(Debug, Clone, PartialEq, Default)]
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
    /// Skill Scout: `None` inherits global, `@chat` follows the chat.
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
            parent_id,
            ephemeral_parent_id,
            ..Default::default()
        }
    }

    pub fn set_status(&mut self, status: AgentStatus) {
        // Keep `interrupted` through the post-interrupt idle tick; clear on resume.
        if status == AgentStatus::Executing {
            self.interrupted = false;
        }
        // Mirror Saturn's atomic clear: leaving errored drops the banner too.
        if status != AgentStatus::Errored {
            self.error_message = None;
        }
        // A terminated turn never sends its compaction terminal event.
        if status == AgentStatus::Terminated {
            self.clear_compaction();
        }
        self.status = status;
    }

    /// Takes the server's fields from a `/graph` node; client-only state stays.
    pub fn refresh(&mut self, node: Self) {
        self.set_status(node.status);
        self.title = node.title;
        self.role = node.role;
        self.workstream = node.workstream;
        self.parent_id = node.parent_id;
        self.ephemeral_parent_id = node.ephemeral_parent_id;
        self.avatar_path = node.avatar_path;
        self.error_message = node.error_message;
        self.removal_deadline = None;
        // The next save writes an edited binding, so it must stay the user's.
        if !self.model_binding_edited {
            self.model = node.model;
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral_parent_id.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::AgentStatus;

    #[test]
    fn wire_status_round_trips_and_unknown_reads_idle() {
        for status in [
            AgentStatus::Idle,
            AgentStatus::Executing,
            AgentStatus::Reconnecting,
            AgentStatus::Errored,
            AgentStatus::Terminated,
        ] {
            assert_eq!(AgentStatus::from_wire(status.label()), status);
        }
        assert_eq!(AgentStatus::from_wire("bogus"), AgentStatus::Idle);
    }
}
