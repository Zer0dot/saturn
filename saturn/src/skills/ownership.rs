//! Skill edit/delete authorization (orphan-rule A) for the agent tools
//! `update_skill`/`delete_skill`, gated by `created_by_agent_id`. A skill
//! must never be permanently un-editable: no owner, a terminated owner, or
//! a hard-deleted owner row all open edit/delete to any agent (attribution
//! stays for audit; the artifact stays live). REST `PUT`/`DELETE
//! /skills/{name}` bypasses this gate entirely.

use crate::db::{self, AgentStatus, Skill, SqlitePool};

/// True iff caller may edit/delete `skill`; errors only on owner-lookup failure.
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
