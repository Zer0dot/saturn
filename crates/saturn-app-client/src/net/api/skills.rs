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

#[cfg(feature = "ui-production")]
mod shared {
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

    // A pure encoder also makes path-boundary behavior testable outside WASM.
    fn skill_segment(value: &str) -> String {
        let mut out = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                out.push(char::from(byte));
            } else {
                use std::fmt::Write;
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out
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

    fn skill_url(name: &str) -> Result<String, String> {
        Ok(format!(
            "{BASE_URL}/skills/{}",
            skill_segment(checked_skill_name(name)?)
        ))
    }

    pub async fn fetch_skills() -> Result<Vec<SkillSummary>, String> {
        api_call(
            get(&format!("{BASE_URL}/skills")),
            None,
            "fetch_skills",
            false,
        )
        .await
    }

    pub async fn fetch_skill(name: &str) -> Result<SkillDetail, String> {
        api_call(get(&skill_url(name)?), None, "fetch_skill", false).await
    }

    pub async fn fetch_skill_file(name: &str, file_path: &str) -> Result<String, String> {
        if !saturn_app_client::surfaces::loadout::valid_support_path(file_path) {
            return Err("Only contained supporting text files can be opened here".into());
        }
        let path = file_path
            .split('/')
            .map(skill_segment)
            .collect::<Vec<_>>()
            .join("/");
        super::super::api_send(
            get(&format!("{}/files/{path}", skill_url(name)?)),
            None,
            "skill_file",
            false,
        )
        .await?
        .text()
        .await
        .map_err(|_| "Could not read supporting text".into())
    }

    /// One shared-body write only; does not rename the skill or rewrite files or metadata.
    pub async fn update_skill_body(name: &str, body: &str) -> Result<(), String> {
        super::super::api_send(
            super::super::put(&skill_url(name)?),
            Some(&serde_json::json!({"body":body})),
            "update_skill_body",
            false,
        )
        .await
        .map(|_| ())
    }

    /// Why a fork was refused.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ForkSkillError {
        NameTaken,
        Failed,
    }

    /// Copy `source` as `name`; the copy is operator-owned and unattached.
    pub async fn fork_skill(source: &str, name: &str) -> Result<SkillSummary, ForkSkillError> {
        let url = format!(
            "{}/fork",
            skill_url(source).map_err(|_| ForkSkillError::Failed)?
        );
        checked_skill_name(name).map_err(|_| ForkSkillError::Failed)?;
        let response = super::super::post(&url)
            .json(&serde_json::json!({ "name": name }))
            .map_err(|_| ForkSkillError::Failed)?
            .send()
            .await
            .map_err(|_| ForkSkillError::Failed)?;
        match response.status() {
            201 => response.json().await.map_err(|_| ForkSkillError::Failed),
            409 => Err(ForkSkillError::NameTaken),
            _ => Err(ForkSkillError::Failed),
        }
    }

    /// A name the runtime accepts for a skill.
    pub fn valid_skill_name(name: &str) -> bool {
        checked_skill_name(name).is_ok()
    }

    pub async fn attach_agent_skill(agent_id: &str, name: &str) -> Result<(), String> {
        let url = format!(
            "{BASE_URL}/agents/{}/skills/{}",
            skill_segment(agent_id),
            skill_segment(checked_skill_name(name)?)
        );
        super::super::api_send(super::super::post(&url), None, "attach_agent_skill", false)
            .await
            .map(|_| ())
    }

    pub async fn detach_agent_skill(agent_id: &str, name: &str) -> Result<(), String> {
        let url = format!(
            "{BASE_URL}/agents/{}/skills/{}",
            skill_segment(agent_id),
            skill_segment(checked_skill_name(name)?)
        );
        super::super::api_send(
            super::super::delete(&url),
            None,
            "detach_agent_skill",
            false,
        )
        .await
        .map(|_| ())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn skill_routes_encode_segments_and_reject_invalid_names() {
            assert_eq!(skill_segment("résumé /?#"), "r%C3%A9sum%C3%A9%20%2F%3F%23");
            for name in ["", ".", "..", "a/b", "Upper", "résumé"] {
                assert!(skill_url(name).is_err());
            }
            assert_eq!(
                skill_url("review-brief").unwrap(),
                "/api/v1/skills/review-brief"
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
