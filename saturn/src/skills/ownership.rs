//! Skill edit/delete authorization (orphan-rule A) for the agent tools
//! `update_skill`/`delete_skill`, gated by `created_by_agent_id`. A skill
//! must never be permanently un-editable: no owner, a terminated owner, a
//! hard-deleted owner row, or a deleted owning canvas all open edit/delete to
//! any agent (attribution stays for audit; the artifact stays live). REST
//! `PUT`/`DELETE /skills/{name}` bypasses this gate entirely.

use crate::db::{self, AgentStatus, Skill, SqlitePool};

/// Why an agent may not edit or delete a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// Another agent on this canvas owns it and is not terminated.
    OwnerActive,
    /// An agent on another canvas, which still exists, owns it.
    OtherCanvas,
}

/// `None` iff caller may edit/delete `skill`; errors only on lookup failure.
///
/// This canvas cannot see another canvas's agents, so a skill attributed to
/// an agent there stays locked while that canvas is registered. A canvas
/// missing from the registry was deleted, and its skills are owner-terminated.
pub async fn edit_denial(
    pool: &SqlitePool,
    skill: &Skill,
    caller_id: &str,
    own_canvas: &str,
) -> Result<Option<Denial>, sqlx::Error> {
    let Some(owner) = skill.created_by_agent_id.as_deref() else {
        // Operator-imported skill, no attributed owner — open to all agents.
        return Ok(None);
    };
    if let Some(canvas) = db::skill_canvas(pool, &skill.name)
        .await?
        .filter(|canvas| canvas != own_canvas)
    {
        return Ok(db::canvas_registered(pool, &canvas)
            .await?
            .then_some(Denial::OtherCanvas));
    }
    if owner == caller_id {
        return Ok(None);
    }
    // Decay: a terminated (or vanished) owner releases the lock.
    match db::get_agent(pool, owner).await? {
        Some(a) if a.status != AgentStatus::Terminated => Ok(Some(Denial::OwnerActive)),
        _ => Ok(None),
    }
}

/// True iff caller may edit/delete `skill`; see [`edit_denial`].
pub async fn can_edit(
    pool: &SqlitePool,
    skill: &Skill,
    caller_id: &str,
    own_canvas: &str,
) -> Result<bool, sqlx::Error> {
    Ok(edit_denial(pool, skill, caller_id, own_canvas)
        .await?
        .is_none())
}
