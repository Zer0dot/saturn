//! Skill edit/delete authorization (orphan-rule A).
//!
//! A skill is attributed to its creator (`created_by_agent_id`). The agent
//! tools `update_skill`/`delete_skill` are owner-gated, with release paths so
//! a skill never becomes permanently un-editable:
//!   - **No owner** (operator-imported, `created_by_agent_id IS NULL`) → any
//!     agent may edit/delete.
//!   - **Terminated owner** → any agent may edit/delete (the author is gone;
//!     attribution stays for the audit trail, but the artifact stays live).
//!   - **Owner row vanished** (agent hard-deleted) → any agent may edit/delete.
//!
//! REST operators bypass this entirely — `PUT`/`DELETE /skills/{name}` always
//! succeed. This gate only governs the agent-tool path.

use crate::db::{self, AgentStatus, Skill, SqlitePool};

/// True iff `caller_id` may edit or delete `skill` via the agent tools.
/// Errors only on a DB failure looking up the owner's status.
pub async fn can_edit(
    pool: &SqlitePool,
    skill: &Skill,
    caller_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(owner) = skill.created_by_agent_id.as_deref() else {
        // Operator-imported skill, no attributed owner — open to all agents.
        return Ok(true);
    };
    if owner == caller_id {
        return Ok(true);
    }
    // Decay: a terminated (or vanished) owner releases the lock.
    match db::get_agent(pool, owner).await? {
        Some(a) => Ok(a.status == AgentStatus::Terminated),
        None => Ok(true),
    }
}
