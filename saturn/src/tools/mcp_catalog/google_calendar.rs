use super::{CatalogEntry, RemoteCatalogPart};
use serde_json::json;

pub(super) fn entry() -> CatalogEntry {
    CatalogEntry {
        slug: "google-calendar".into(),
        name: "Google Calendar".into(),
        description: "Look up events on demand via Google’s Calendar MCP server. \
                      Self-hosted OAuth; suggests read-only event access."
            .into(),
        tags: vec!["calendar".into(), "scheduling".into(), "google".into()],
        verified_at: "2026-12-18".into(),
        http_integration: None,
        watcher: None,
        remote_mcp: Some(RemoteCatalogPart {
            // v1self is Google's endpoint for clients without form elicitation.
            url: "https://calendarmcp.googleapis.com/mcp/v1self".into(),
            oauth_guide: json!({
                "client_url": "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true",
                "steps": [
                    "Copy Saturn’s redirect URI. Open Google personal mode below with your Calendar account and select or create a dedicated project.",
                    "Name the Web application, add the exact URI under Authorized redirect URIs and keep Use this client for an AI-powered agent checked. Review Google’s terms and continue.",
                    "Enter the client ID and secret only in this form, never in chat. Select only calendar.events.readonly to read events across accessible calendars. Save and sign in."
                ],
                "recommended_scopes": ["https://www.googleapis.com/auth/calendar.events.readonly"]
            }),
        }),
        post_install_note: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::create_remote_mcp_integration::validated_guide;

    #[test]
    fn calendar_setup_suggests_only_reading_events_on_the_non_eliciting_endpoint() {
        let calendar = entry().remote_mcp.unwrap();
        let guide = validated_guide(&calendar.oauth_guide).unwrap();
        assert_eq!(
            calendar.url,
            "https://calendarmcp.googleapis.com/mcp/v1self"
        );
        assert_eq!(
            guide["recommended_scopes"],
            json!(["https://www.googleapis.com/auth/calendar.events.readonly"])
        );
    }
}
