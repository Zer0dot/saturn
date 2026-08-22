use serde::Deserialize;

/// One row of `GET /agents/{id}/skills` — a skill joined with the agent's
/// attachment metadata. `attachment_last_used_at`/`use_count` are this
/// agent's invocations; `last_used_at` is canvas-wide.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AttachedSkillEntry {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub when_to_use: Option<String>,
    #[serde(default)]
    pub argument_hint: Option<String>,
    pub attached_at: i64,
    pub attached_by: String,
    #[serde(default)]
    pub attachment_last_used_at: Option<i64>,
    #[serde(default)]
    pub use_count: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
}

/// Bumped on every `skill.attached` / `skill.detached` event. The LOADOUT
/// tab's list is a `use_resource` keyed on this, so scout/agent curation
/// refreshes an open panel without holding rows in a context signal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillLoadoutRevision(pub u32);
