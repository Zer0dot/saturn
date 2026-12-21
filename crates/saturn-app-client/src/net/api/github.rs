use serde::Deserialize;

use serde_json::json;

use super::{delete, get, post, put};
use crate::models::{GithubAuthMode, GithubAuthState, GithubCandidate, GithubPatState, UserRef};

/// One installed repository plus whether it's in the active canvas pool.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GithubRepoItem {
    pub id: i64,
    pub full_name: String,
    pub in_pool: bool,
}

/// Which repositories a canvas's repo pool opens to its agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GithubPoolMode {
    /// Every installed repository.
    All,
    /// The repositories flagged `in_pool`.
    Selected,
    /// None beyond each agent's own grants.
    None,
}

/// `GET /auth/github/repositories` response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GithubRepoList {
    pub repositories: Vec<GithubRepoItem>,
    pub mode: GithubPoolMode,
    /// What the caller may change.
    #[serde(default)]
    pub can: GithubCapabilities,
}

/// What of the GitHub setup the caller may change, one flag per action;
/// absent flags deny except grant_repo, which can be unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct GithubCapabilities {
    pub install: bool,
    pub pool_edit: bool,
    pub select_installation: bool,
    pub disconnect: bool,
    pub forget_app: bool,
    pub pat_save: bool,
    pub pat_remove: bool,
    pub pat_mode: bool,
    /// May install from the default canvas (offered as a link elsewhere).
    pub install_default: bool,
    /// May approve an agent's repository request.
    pub grant_repo: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubStatusResponse {
    connected: bool,
    #[serde(default)]
    provisioned: bool,
    #[serde(default)]
    key_error: bool,
    #[serde(default)]
    app_unreachable: bool,
    #[serde(default)]
    stale: bool,
    #[serde(default)]
    suspended: bool,
    candidates: Option<Vec<GithubCandidate>>,
    source: Option<String>,
    owner_login: Option<String>,
    account_login: Option<String>,
    bot_login: Option<String>,
    repository_selection: Option<String>,
    connected_by: Option<UserRef>,
    auth_mode: Option<String>,
    #[serde(default)]
    pat_configured: bool,
    pat_login: Option<String>,
    #[serde(default)]
    pat_invalid: bool,
    #[serde(default)]
    pat_key_error: bool,
    #[serde(default)]
    pat_stale: bool,
    #[serde(default)]
    can: GithubCapabilities,
}

/// Combined GitHub state: the App connect-panel half + the PAT half.
#[derive(Debug, Clone, PartialEq)]
pub struct GithubStatus {
    pub app_source: Option<String>,
    pub auth: GithubAuthState,
    pub pat: GithubPatState,
    /// What the caller may change.
    pub can: GithubCapabilities,
}

/// Maps the PAT half of the status; unknown/absent `auth_mode` = App.
fn map_github_pat(body: &GithubStatusResponse) -> GithubPatState {
    GithubPatState {
        mode: match body.auth_mode.as_deref() {
            Some("pat") => GithubAuthMode::Pat,
            _ => GithubAuthMode::App,
        },
        configured: body.pat_configured,
        login: body.pat_login.clone(),
        invalid: body.pat_invalid,
        key_error: body.pat_key_error,
        stale: body.pat_stale,
    }
}

/// Maps status to connect-panel state; checks below run in precedence order.
fn map_github_status(body: GithubStatusResponse) -> GithubAuthState {
    if body.key_error {
        return GithubAuthState::KeyError;
    }
    if body.provisioned && body.app_unreachable {
        // Beats a stale connected row: the App itself is gone on GitHub.
        return GithubAuthState::AppUnreachable {
            source: body.source,
            owner_login: body.owner_login,
        };
    }
    if !body.provisioned {
        return GithubAuthState::NotProvisioned;
    }
    if body.connected {
        return GithubAuthState::Connected {
            account: body.account_login.unwrap_or_default(),
            bot_login: body.bot_login.unwrap_or_default(),
            repository_selection: body.repository_selection.unwrap_or_default(),
            connected_by: body.connected_by,
            source: body.source,
            suspended: body.suspended,
            stale: body.stale,
        };
    }
    if let Some(candidates) = body.candidates.filter(|c| !c.is_empty()) {
        return GithubAuthState::PickInstallation { candidates };
    }
    GithubAuthState::Provisioned {
        source: body.source,
        owner_login: body.owner_login,
    }
}

/// `GET /auth/github/status` — reconciles against GitHub server-side.
/// `force` adds `?refresh=1` to bypass the server's 60s reconcile cache
/// (settings-panel open / pending-install landings).
pub async fn fetch_github_status(force: bool) -> Result<GithubStatus, String> {
    let query = if force { "?refresh=1" } else { "" };
    let body: GithubStatusResponse = get(format!("auth/github/status{query}"))
        .json::<_, String>("fetch_github_status")
        .await?;
    Ok(GithubStatus {
        app_source: body.source.clone(),
        pat: map_github_pat(&body),
        can: body.can,
        auth: map_github_status(body),
    })
}

/// `PUT /auth/github/pat`: store (or replace) a personal access token —
/// validated server-side against GitHub before anything is written.
pub async fn put_github_pat(token: String) -> Result<(), String> {
    put("auth/github/pat")
        .body(json!({ "token": token }))
        .verbose()
        .unit("put_github_pat")
        .await
}

/// `DELETE /auth/github/pat`: forget the stored token (local-only).
pub async fn delete_github_pat() -> Result<(), String> {
    delete("auth/github/pat")
        .verbose()
        .unit("delete_github_pat")
        .await
}

/// `POST /auth/github/mode`: pick the active credential (`"app"` | `"pat"`).
pub async fn post_github_auth_mode(mode: &str) -> Result<(), String> {
    post("auth/github/mode")
        .body(json!({ "mode": mode }))
        .verbose()
        .unit("post_github_auth_mode")
        .await
}

/// `POST /auth/github/installation`: connect one of the live installations
/// offered by the picker.
pub async fn post_github_select_installation(installation_id: i64) -> Result<(), String> {
    post("auth/github/installation")
        .body(json!({ "installation_id": installation_id }))
        .verbose()
        .unit("post_github_select_installation")
        .await
}

/// `POST /auth/github/disconnect` — uninstalls the App from its account on
/// GitHub, then clears local state; 502 when GitHub is unreachable.
pub async fn post_github_disconnect() -> Result<(), String> {
    post("auth/github/disconnect")
        .unit("post_github_disconnect")
        .await
}

/// `POST /auth/github/app/deprovision`: drops the self-provisioned App's key
/// and installation; 409 for config/env Apps (no DB row to deprovision).
pub async fn post_github_app_deprovision() -> Result<(), String> {
    post("auth/github/app/deprovision")
        .verbose()
        .unit("post_github_app_deprovision")
        .await
}

/// `GET /auth/github/repositories`: installed repos with pool flags.
pub async fn fetch_github_repositories() -> Result<GithubRepoList, String> {
    get("auth/github/repositories")
        .verbose()
        .json("fetch_github_repositories")
        .await
}

/// `DELETE /auth/github/pool`: the pool opens no repository.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn delete_github_pool() -> Result<(), String> {
    delete("auth/github/pool")
        .verbose()
        .unit("delete_github_pool")
        .await
}

/// `PUT /auth/github/pool`: an empty list selects All; a nonempty list stays Selected.
pub async fn put_github_pool(repo_ids: Vec<i64>) -> Result<(), String> {
    put("auth/github/pool")
        .body(json!({ "repo_ids": repo_ids }))
        .verbose()
        .unit("put_github_pool")
        .await
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn parse(json: serde_json::Value) -> GithubAuthState {
        map_github_status(serde_json::from_value(json).expect("status shape"))
    }

    fn parse_pat(json: serde_json::Value) -> GithubPatState {
        map_github_pat(&serde_json::from_value(json).expect("status shape"))
    }

    #[test]
    fn grant_repo_distinguishes_allow_deny_and_missing() {
        for (json, expected) in [
            (
                json!({ "connected": true, "can": { "grant_repo": true } }),
                Some(true),
            ),
            (
                json!({ "connected": true, "can": { "grant_repo": false } }),
                Some(false),
            ),
            (json!({ "connected": true, "can": {} }), None),
            (json!({ "connected": true }), None),
        ] {
            let status: GithubStatusResponse = serde_json::from_value(json).unwrap();
            assert_eq!(status.can.grant_repo, expected);
            assert!(!status.can.install);
        }
    }

    #[test]
    fn pat_half_maps_mode_login_and_flags() {
        use GithubAuthMode::{App, Pat};
        assert_eq!(GithubPatState::default().mode, App);
        let octocat = Some("octocat".to_string());
        for (json, expected) in [
            // Older servers without PAT support must map to a benign default.
            (
                json!({"connected": false, "provisioned": false, "key_error": false}),
                GithubPatState::default(),
            ),
            (
                json!({"connected": false, "provisioned": false, "key_error": false,
                    "auth_mode": "pat", "pat_configured": true, "pat_login": "octocat",
                    "pat_invalid": true, "pat_stale": true}),
                GithubPatState {
                    mode: Pat,
                    configured: true,
                    login: octocat.clone(),
                    invalid: true,
                    stale: true,
                    key_error: false,
                },
            ),
            (
                json!({"connected": true, "provisioned": true, "key_error": false,
                    "auth_mode": "app", "pat_configured": true, "pat_login": "octocat"}),
                GithubPatState {
                    mode: App,
                    configured: true,
                    login: octocat,
                    ..Default::default()
                },
            ),
            (
                json!({"connected": false, "provisioned": false, "key_error": false,
                    "auth_mode": "pat", "pat_configured": true, "pat_key_error": true}),
                GithubPatState {
                    mode: Pat,
                    configured: true,
                    key_error: true,
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(parse_pat(json.clone()), expected, "{json}");
        }
    }

    #[test]
    fn status_maps_to_connect_panel_state_in_precedence_order() {
        let connected =
            |selection: &str, source: Option<&str>, suspended, stale| GithubAuthState::Connected {
                account: "acme".into(),
                bot_login: "saturn[bot]".into(),
                repository_selection: selection.into(),
                connected_by: None,
                source: source.map(Into::into),
                suspended,
                stale,
            };
        for (json, expected) in [
            // key_error wins over source/owner and even a stale connected row.
            (
                json!({"configured": false, "connected": false, "provisioned": false,
                    "url_configured": true, "key_error": true, "source": "manifest",
                    "owner_login": "acme"}),
                GithubAuthState::KeyError,
            ),
            (
                json!({"configured": false, "connected": true, "provisioned": false,
                    "url_configured": true, "key_error": true, "account_login": "acme",
                    "bot_login": "saturn[bot]", "repository_selection": "selected"}),
                GithubAuthState::KeyError,
            ),
            (
                json!({"connected": false, "provisioned": false, "key_error": false}),
                GithubAuthState::NotProvisioned,
            ),
            // The App is gone on GitHub: that wins over the last-known install.
            (
                json!({"connected": true, "provisioned": true, "key_error": false,
                    "app_unreachable": true, "source": "manifest", "owner_login": "acme",
                    "account_login": "acme", "bot_login": "saturn[bot]"}),
                GithubAuthState::AppUnreachable {
                    source: Some("manifest".into()),
                    owner_login: Some("acme".into()),
                },
            ),
            (
                json!({"configured": true, "connected": false, "provisioned": true,
                    "url_configured": true, "key_error": false,
                    "source": "manifest", "owner_login": "acme-org"}),
                GithubAuthState::Provisioned {
                    source: Some("manifest".into()),
                    owner_login: Some("acme-org".into()),
                },
            ),
            (
                json!({"configured": true, "connected": true, "provisioned": true,
                    "url_configured": true, "key_error": false, "source": "manifest",
                    "account_login": "acme", "bot_login": "saturn[bot]",
                    "repository_selection": "selected"}),
                connected("selected", Some("manifest"), false, false),
            ),
            (
                json!({"connected": true, "provisioned": true, "key_error": false,
                    "suspended": true, "stale": true, "account_login": "acme",
                    "bot_login": "saturn[bot]", "repository_selection": "all"}),
                connected("all", None, true, true),
            ),
            (
                json!({"connected": true, "provisioned": true, "key_error": false,
                    "suspended": true, "account_login": "acme",
                    "bot_login": "saturn[bot]", "repository_selection": "all"}),
                connected("all", None, true, false),
            ),
            (
                json!({"connected": true, "provisioned": true, "key_error": false,
                    "stale": true, "account_login": "acme",
                    "bot_login": "saturn[bot]", "repository_selection": "all"}),
                connected("all", None, false, true),
            ),
        ] {
            assert_eq!(parse(json.clone()), expected, "{json}");
        }
    }

    #[test]
    fn candidates_map_to_pick_installation() {
        let s = parse(json!({
            "connected": false, "provisioned": true, "key_error": false,
            "candidates": [
                {"installation_id": 1, "account_login": "octocat",
                 "account_type": "User"},
                {"installation_id": 2, "account_login": "acme-org",
                 "suspended": true}
            ]
        }));
        match s {
            GithubAuthState::PickInstallation { candidates } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].installation_id, 1);
                assert!(candidates[1].suspended);
            }
            other => panic!("expected PickInstallation, got {other:?}"),
        }
    }
}
