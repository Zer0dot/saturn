use serde::Deserialize;

use super::{api_call, get, BASE_URL};
use crate::models::AttachedSkillEntry;

#[derive(Debug, Deserialize)]
struct AgentSkillsResponse {
    skills: Vec<AttachedSkillEntry>,
}

/// The agent's loadout: attached skills + per-attachment usage metadata.
pub async fn fetch_agent_skills(agent_id: &str) -> Result<Vec<AttachedSkillEntry>, String> {
    let resp: AgentSkillsResponse = api_call(
        get(&format!("{BASE_URL}/agents/{agent_id}/skills")),
        None,
        "fetch_agent_skills",
        false,
    )
    .await?;
    Ok(resp.skills)
}
