use super::{CatalogEntry, RemoteCatalogPart};
use serde_json::json;

const CLIENT_URL: &str = "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true";

pub(super) fn gmail() -> CatalogEntry {
    CatalogEntry {
        slug: "gmail".into(),
        name: "Gmail".into(),
        description: "Self-hosted Saturn only. Search Gmail threads and read messages on demand via Google's remote MCP server. Recommends read-only message access; no inbox watcher.".into(),
        tags: vec!["email".into(), "google".into()],
        verified_at: "2026-12-18".into(),
        http_integration: None,
        watcher: None,
        remote_mcp: Some(RemoteCatalogPart {
            url: "https://gmailmcp.googleapis.com/mcp/v1self".into(),
            oauth_guide: json!({
                "client_url": CLIENT_URL,
                "steps": [
                    "Open Google Cloud personal mode below with the Gmail account to connect. Create or select a personal project.",
                    "Name a Web application client. Add the exact Saturn redirect URI above under Authorized redirect URIs. Keep Use this client for an AI-powered agent checked, review the terms and continue.",
                    "Enter the Client ID and Client secret only in this form. Select only gmail.messages.readonly to search and read mail across this account. Save, then continue to Google."
                ],
                "recommended_scopes": ["https://www.googleapis.com/auth/gmail.messages.readonly"]
            }),
        }),
        post_install_note: None,
    }
}

pub(super) fn calendar() -> CatalogEntry {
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
                "client_url": CLIENT_URL,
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
    fn google_entries_recommend_only_reads_on_the_non_eliciting_endpoint() {
        for (entry, slug, name, url, scope) in [
            (
                gmail(),
                "gmail",
                "Gmail",
                "https://gmailmcp.googleapis.com/mcp/v1self",
                "gmail.messages.readonly",
            ),
            (
                calendar(),
                "google-calendar",
                "Google Calendar",
                "https://calendarmcp.googleapis.com/mcp/v1self",
                "calendar.events.readonly",
            ),
        ] {
            assert_eq!((entry.slug.as_str(), entry.name.as_str()), (slug, name));
            let remote = entry.remote_mcp.unwrap();
            assert_eq!(remote.url, url);
            let guide = validated_guide(&remote.oauth_guide).unwrap();
            let full_scope = format!("https://www.googleapis.com/auth/{scope}");
            assert_eq!(guide["recommended_scopes"], json!([full_scope]));
            assert_eq!(guide["client_url"], "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true");
            assert!(guide["steps"][2].as_str().unwrap().contains(scope));
        }
    }
}
