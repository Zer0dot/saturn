use serde::Deserialize;

use super::get;
use crate::models::AttachedSkillEntry;

#[derive(Debug, Deserialize)]
struct AgentSkillsResponse {
    skills: Vec<AttachedSkillEntry>,
}

/// The agent's loadout: attached skills + per-attachment usage metadata.
pub async fn fetch_agent_skills(agent_id: &str) -> Result<Vec<AttachedSkillEntry>, String> {
    get(format!("agents/{agent_id}/skills"))
        .json("fetch_agent_skills")
        .await
        .map(|resp: AgentSkillsResponse| resp.skills)
}

#[cfg(feature = "ui-production")]
mod shared {
    use saturn_app_client::canvas::encode_path_segment;

    use super::super::{delete, post, put, ApiError};
    use super::*;

    /// Shared canvas skill metadata; unknown server fields remain server-owned.
    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub struct SkillSummary {
        pub name: String,
        pub description: String,
        pub when_to_use: Option<String>,
        pub argument_hint: Option<String>,
        pub disable_model_invocation: bool,
        pub user_invocable: bool,
        pub created_by_agent_id: Option<String>,
        pub created_at: i64,
        pub updated_at: i64,
        pub last_used_at: Option<i64>,
        pub associations: Vec<SkillAssociation>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub struct SkillAssociation {
        pub agent_id: String,
        pub attached_by: String,
        pub attached_at: i64,
        pub last_used_at: Option<i64>,
        pub use_count: i64,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub struct SupportingFileEntry {
        pub path: String,
        pub size_bytes: u64,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub struct SkillDetail {
        #[serde(flatten)]
        pub summary: SkillSummary,
        pub body: String,
        pub files: Vec<SupportingFileEntry>,
    }

    fn checked_skill_name(name: &str) -> Result<&str, String> {
        let valid = name.len() <= 64
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        valid
            .then_some(name)
            .ok_or_else(|| "Invalid skill name".into())
    }

    fn skill_path(name: &str) -> Result<String, String> {
        Ok(format!(
            "skills/{}",
            encode_path_segment(checked_skill_name(name)?)
        ))
    }

    pub async fn fetch_skills() -> Result<Vec<SkillSummary>, String> {
        get("skills").json("fetch_skills").await
    }

    pub async fn fetch_skill(name: &str) -> Result<SkillDetail, String> {
        get(skill_path(name)?).json("fetch_skill").await
    }

    pub async fn fetch_skill_file(name: &str, file_path: &str) -> Result<String, String> {
        if !saturn_app_client::surfaces::loadout::valid_support_path(file_path) {
            return Err("Only contained supporting text files can be opened here".into());
        }
        let path = file_path
            .split('/')
            .map(encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        get(format!("{}/files/{path}", skill_path(name)?))
            .send("skill_file")
            .await?
            .text()
            .await
            .map_err(|_| "Could not read supporting text".into())
    }

    /// One shared-body write only; does not rename the skill or rewrite files or metadata.
    pub async fn update_skill_body(name: &str, body: &str) -> Result<(), String> {
        put(skill_path(name)?)
            .body(serde_json::json!({"body":body}))
            .unit("update_skill_body")
            .await
    }

    /// Why a fork was refused.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ForkSkillError {
        NameTaken,
        Failed,
    }

    /// Copy `source` as `name`; the copy is operator-owned and unattached.
    pub async fn fork_skill(source: &str, name: &str) -> Result<SkillSummary, ForkSkillError> {
        let source = skill_path(source).map_err(|_| ForkSkillError::Failed)?;
        checked_skill_name(name).map_err(|_| ForkSkillError::Failed)?;
        let forked = post(format!("{source}/fork"))
            .body(serde_json::json!({ "name": name }))
            .accept(201..=201)
            .json::<_, ApiError>("fork_skill")
            .await;
        forked.map_err(|e| match e.status() {
            Some(409) => ForkSkillError::NameTaken,
            _ => ForkSkillError::Failed,
        })
    }

    /// A name the runtime accepts for a skill.
    pub fn valid_skill_name(name: &str) -> bool {
        checked_skill_name(name).is_ok()
    }

    fn agent_skill_path(agent_id: &str, name: &str) -> Result<String, String> {
        let agent = encode_path_segment(agent_id);
        Ok(format!("agents/{agent}/{}", skill_path(name)?))
    }

    pub async fn attach_agent_skill(agent_id: &str, name: &str) -> Result<(), String> {
        post(agent_skill_path(agent_id, name)?)
            .unit("attach_agent_skill")
            .await
    }

    pub async fn detach_agent_skill(agent_id: &str, name: &str) -> Result<(), String> {
        delete(agent_skill_path(agent_id, name)?)
            .unit("detach_agent_skill")
            .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn skill_routes_encode_segments_and_reject_invalid_names() {
            for name in ["", ".", "..", "a/b", "Upper", "résumé"] {
                assert!(skill_path(name).is_err());
            }
            let skill = skill_path("review-brief").unwrap();
            assert_eq!(crate::net::api::url(skill), "/api/v1/skills/review-brief");
            assert_eq!(
                agent_skill_path("a/b", "review-brief").unwrap(),
                "agents/a%2Fb/skills/review-brief"
            );
        }

        #[test]
        fn skill_detail_matches_flattened_existing_wire() {
            let detail: SkillDetail = serde_json::from_value(serde_json::json!({
            "name":"review", "description":"Review carefully", "body":"Instructions",
            "files":[{"path":"reference.md","size_bytes":12}], "frontmatter":{"name":"review"}, "updated_at":5,
            "disable_model_invocation":false, "user_invocable":true, "created_at":1, "associations":[]
        })).unwrap();
            assert_eq!(detail.summary.name, "review");
            assert_eq!(detail.body, "Instructions");
            assert_eq!(detail.files[0].size_bytes, 12);
        }
    }
}

#[cfg(feature = "ui-production")]
pub use shared::*;
