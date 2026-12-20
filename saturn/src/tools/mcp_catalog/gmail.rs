use super::{CatalogEntry, RemoteCatalogPart};
use serde_json::json;

pub(super) fn entry() -> CatalogEntry {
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
                "client_url": "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::create_remote_mcp_integration::validated_guide;

    #[test]
    fn gmail_recommends_only_message_reads_on_the_non_eliciting_endpoint() {
        let remote = entry().remote_mcp.unwrap();
        assert_eq!(remote.url, "https://gmailmcp.googleapis.com/mcp/v1self");
        let guide = validated_guide(&remote.oauth_guide).unwrap();
        assert_eq!(
            guide["recommended_scopes"],
            json!(["https://www.googleapis.com/auth/gmail.messages.readonly"])
        );
        assert_eq!(guide["client_url"], "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true");
    }
}
