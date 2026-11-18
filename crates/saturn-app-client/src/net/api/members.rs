//! Members and invite links of the canvas this page is served under.

use serde::Deserialize;

use super::{api_call, delete, get, post, settings::encode_path_segment, BASE_URL};

/// One row of `GET /canvas/members`: owners first, then in join order.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CanvasMember {
    pub user_id: String,
    /// `None` when the user row is gone.
    #[serde(default)]
    pub display_name: Option<String>,
    pub role: String,
}

impl CanvasMember {
    pub fn is_owner(&self) -> bool {
        self.role == "owner"
    }
}

/// `POST /canvas/invites`; the link is built client-side from the token.
#[derive(Debug, Clone, Deserialize)]
pub struct CreatedInvite {
    pub token: String,
}

pub async fn fetch_canvas_members() -> Result<Vec<CanvasMember>, String> {
    api_call(
        get(&format!("{BASE_URL}/canvas/members")),
        None,
        "fetch_canvas_members",
        false,
    )
    .await
}

pub async fn create_canvas_invite() -> Result<CreatedInvite, String> {
    api_call(
        post(&format!("{BASE_URL}/canvas/invites")),
        None,
        "create_canvas_invite",
        false,
    )
    .await
}

fn member_url(user_id: &str) -> String {
    format!("{BASE_URL}/canvas/members/{}", encode_path_segment(user_id))
}

fn remove_outcome(status: u16) -> Result<(), &'static str> {
    match status {
        200..=299 => Ok(()),
        403 => Err("Only an owner of this canvas can remove members."),
        404 => Err("That user is no longer a member."),
        409 => Err("A canvas must keep at least one owner."),
        _ => Err("Could not remove the member. Try again."),
    }
}

/// `DELETE /canvas/members/{user_id}` (owners only).
pub async fn remove_canvas_member(user_id: &str) -> Result<(), &'static str> {
    let status = delete(&member_url(user_id))
        .send()
        .await
        .map_or(0, |response| response.status());
    remove_outcome(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_wire_shape_and_routes() {
        let members: Vec<CanvasMember> = serde_json::from_str(
            r#"[{"user_id":"u1","display_name":"Ada","role":"owner","added_at":1},
                {"user_id":"u2","display_name":null,"role":"member","added_at":2}]"#,
        )
        .unwrap();
        assert!(members[0].is_owner() && !members[1].is_owner());
        assert_eq!(members[1].display_name, None);
        let invite: CreatedInvite = serde_json::from_str(
            r#"{"token":"tok","token_hash":"h","path":"/c/x/#/invite/tok","expires_at":9}"#,
        )
        .unwrap();
        assert_eq!(invite.token, "tok");
        assert_eq!(member_url("a/b"), "/api/v1/canvas/members/a%2Fb");
        saturn_app_client::canvas::with_prefix("/c/x", || {
            assert_eq!(member_url("u2"), "/c/x/api/v1/canvas/members/u2");
        });
    }

    #[test]
    fn removal_statuses_map_to_plain_reasons() {
        assert_eq!(remove_outcome(204), Ok(()));
        assert!(remove_outcome(403).unwrap_err().contains("owner"));
        assert!(remove_outcome(409)
            .unwrap_err()
            .contains("at least one owner"));
        assert!(remove_outcome(404).is_err());
        assert!(remove_outcome(0).is_err());
    }
}
