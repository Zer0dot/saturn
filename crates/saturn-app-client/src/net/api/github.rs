use serde::Deserialize;

use super::{api_call, api_call_unit, get, post, put, BASE_URL};
use crate::models::{GithubAuthState, UserRef};

/// One installed repository plus whether it's in the active canvas pool.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GithubRepoItem {
    pub id: i64,
    pub full_name: String,
    pub in_pool: bool,
}

/// `GET /auth/github/repositories` response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GithubRepoList {
    pub repositories: Vec<GithubRepoItem>,
    pub selection_active: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubStatusResponse {
    #[allow(dead_code)]
    configured: bool,
    connected: bool,
    #[serde(default)]
    provisioned: bool,
    #[serde(default)]
    url_configured: bool,
    #[serde(default)]
    key_error: bool,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    owner_login: Option<String>,
    account_login: Option<String>,
    bot_login: Option<String>,
    repository_selection: Option<String>,
    connected_by: Option<UserRef>,
}

/// Maps status to connect-panel state; checks below run in precedence order.
fn map_github_status(body: GithubStatusResponse) -> GithubAuthState {
    if body.key_error {
        return GithubAuthState::KeyError;
    }
    if !body.provisioned {
        return if body.url_configured {
            GithubAuthState::NotProvisioned
        } else {
            GithubAuthState::NotConfigured
        };
    }
    if !body.connected {
        return GithubAuthState::Provisioned {
            source: body.source,
            owner_login: body.owner_login,
        };
    }
    GithubAuthState::Connected {
        account: body.account_login.unwrap_or_default(),
        bot_login: body.bot_login.unwrap_or_default(),
        repository_selection: body.repository_selection.unwrap_or_default(),
        connected_by: body.connected_by,
        source: body.source,
    }
}

/// `GET /auth/github/status`: omits access token; HTTP 503 -> NotConfigured.
pub async fn fetch_github_status() -> Result<GithubAuthState, String> {
    let resp = get(&format!("{BASE_URL}/auth/github/status"))
        .send()
        .await
        .map_err(|e| format!("fetch_github_status request failed: {e}"))?;

    if resp.status() == 503 {
        return Ok(GithubAuthState::NotConfigured);
    }
    if !resp.ok() {
        return Err(format!(
            "fetch_github_status returned status {}",
            resp.status()
        ));
    }

    let body: GithubStatusResponse = resp
        .json()
        .await
        .map_err(|e| format!("fetch_github_status parse failed: {e}"))?;

    Ok(map_github_status(body))
}

/// `POST /auth/github/disconnect` — clears the GitHub connection. Idempotent.
pub async fn post_github_disconnect() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/disconnect")),
        None,
        "post_github_disconnect",
        false,
    )
    .await
}

/// `POST /auth/github/app/deprovision`: drops the self-provisioned App's key
/// and installation; 409 for config/env Apps (no DB row to deprovision).
pub async fn post_github_app_deprovision() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/app/deprovision")),
        None,
        "post_github_app_deprovision",
        true,
    )
    .await
}

/// `GET /auth/github/repositories`: installed repos with pool flags.
pub async fn fetch_github_repositories() -> Result<GithubRepoList, String> {
    api_call(
        get(&format!("{BASE_URL}/auth/github/repositories")),
        None,
        "fetch_github_repositories",
        true,
    )
    .await
}

/// `PUT /auth/github/pool`: sets the repo pool; empty or all-repos clears it.
pub async fn put_github_pool(repo_ids: Vec<i64>) -> Result<(), String> {
    let body = serde_json::json!({ "repo_ids": repo_ids });
    api_call_unit(
        put(&format!("{BASE_URL}/auth/github/pool")),
        Some(&body),
        "put_github_pool",
        true,
    )
    .await
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn parse(json: serde_json::Value) -> GithubAuthState {
        map_github_status(serde_json::from_value(json).expect("status shape"))
    }

    #[test]
    fn key_error_takes_precedence() {
        // source/owner present alongside key_error; key_error still wins.
        let s = parse(serde_json::json!({
            "configured": false, "connected": false, "provisioned": false,
            "url_configured": true, "key_error": true, "source": "manifest",
            "owner_login": "acme"
        }));
        assert_eq!(s, GithubAuthState::KeyError);
    }

    #[test]
    fn no_app_with_urls_is_not_provisioned() {
        let s = parse(serde_json::json!({
            "configured": false, "connected": false, "provisioned": false,
            "url_configured": true, "key_error": false
        }));
        assert_eq!(s, GithubAuthState::NotProvisioned);
    }

    #[test]
    fn no_app_without_urls_is_not_configured() {
        let s = parse(serde_json::json!({
            "configured": false, "connected": false, "provisioned": false,
            "url_configured": false, "key_error": false
        }));
        assert_eq!(s, GithubAuthState::NotConfigured);
    }

    #[test]
    fn key_error_wins_even_when_install_row_is_stale() {
        // key_error must win even over a stale connected:true install row.
        let s = parse(serde_json::json!({
            "configured": false, "connected": true, "provisioned": false,
            "url_configured": true, "key_error": true,
            "account_login": "acme", "bot_login": "saturn[bot]",
            "repository_selection": "selected"
        }));
        assert_eq!(s, GithubAuthState::KeyError);
    }

    #[test]
    fn provisioned_not_installed_carries_source_and_owner() {
        let s = parse(serde_json::json!({
            "configured": true, "connected": false, "provisioned": true,
            "url_configured": true, "key_error": false,
            "source": "manifest", "owner_login": "acme-org"
        }));
        assert_eq!(
            s,
            GithubAuthState::Provisioned {
                source: Some("manifest".into()),
                owner_login: Some("acme-org".into()),
            }
        );
    }

    #[test]
    fn installed_is_connected() {
        let s = parse(serde_json::json!({
            "configured": true, "connected": true, "provisioned": true,
            "url_configured": true, "key_error": false, "source": "manifest",
            "account_login": "acme", "bot_login": "saturn[bot]",
            "repository_selection": "selected"
        }));
        assert_eq!(
            s,
            GithubAuthState::Connected {
                account: "acme".into(),
                bot_login: "saturn[bot]".into(),
                repository_selection: "selected".into(),
                connected_by: None,
                source: Some("manifest".into()),
            }
        );
    }
}
