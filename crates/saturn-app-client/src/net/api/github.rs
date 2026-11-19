use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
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
    #[serde(default)]
    candidates: Option<Vec<GithubCandidate>>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    owner_login: Option<String>,
    account_login: Option<String>,
    bot_login: Option<String>,
    repository_selection: Option<String>,
    connected_by: Option<UserRef>,
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    pat_configured: bool,
    #[serde(default)]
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
    let url = if force {
        format!("{BASE_URL}/auth/github/status?refresh=1")
    } else {
        format!("{BASE_URL}/auth/github/status")
    };
    let resp = get(&url)
        .send()
        .await
        .map_err(|e| format!("fetch_github_status request failed: {e}"))?;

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
    let body = serde_json::json!({ "token": token });
    api_call_unit(
        put(&format!("{BASE_URL}/auth/github/pat")),
        Some(&body),
        "put_github_pat",
        true,
    )
    .await
}

/// `DELETE /auth/github/pat`: forget the stored token (local-only).
pub async fn delete_github_pat() -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/auth/github/pat")),
        None,
        "delete_github_pat",
        true,
    )
    .await
}

/// `POST /auth/github/mode`: pick the active credential (`"app"` | `"pat"`).
pub async fn post_github_auth_mode(mode: &str) -> Result<(), String> {
    let body = serde_json::json!({ "mode": mode });
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/mode")),
        Some(&body),
        "post_github_auth_mode",
        true,
    )
    .await
}

/// `POST /auth/github/installation`: connect one of the live installations
/// offered by the picker.
pub async fn post_github_select_installation(installation_id: i64) -> Result<(), String> {
    let body = serde_json::json!({ "installation_id": installation_id });
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/installation")),
        Some(&body),
        "post_github_select_installation",
        true,
    )
    .await
}

/// `POST /auth/github/disconnect` — uninstalls the App from its account on
/// GitHub, then clears local state; 502 when GitHub is unreachable.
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

/// `DELETE /auth/github/pool`: the pool opens no repository.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn delete_github_pool() -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/auth/github/pool")),
        None,
        "delete_github_pool",
        true,
    )
    .await
}

/// `PUT /auth/github/pool`: an empty list selects All; a nonempty list stays Selected.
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

    fn parse_pat(json: serde_json::Value) -> GithubPatState {
        map_github_pat(&serde_json::from_value(json).expect("status shape"))
    }

    #[test]
    fn grant_repo_distinguishes_allow_deny_and_missing() {
        for (json, expected) in [
            (
                serde_json::json!({ "connected": true, "can": { "grant_repo": true } }),
                Some(true),
            ),
            (
                serde_json::json!({ "connected": true, "can": { "grant_repo": false } }),
                Some(false),
            ),
            (serde_json::json!({ "connected": true, "can": {} }), None),
            (serde_json::json!({ "connected": true }), None),
        ] {
            let status: GithubStatusResponse = serde_json::from_value(json).unwrap();
            assert_eq!(status.can.grant_repo, expected);
            assert!(!status.can.install);
        }
    }

    #[test]
    fn pat_fields_absent_defaults_to_app_mode() {
        // Older servers without PAT support must map to a benign default.
        let p = parse_pat(serde_json::json!({
            "connected": false, "provisioned": false, "key_error": false
        }));
        assert_eq!(p, GithubPatState::default());
        assert_eq!(p.mode, GithubAuthMode::App);
    }

    #[test]
    fn pat_active_mode_carries_login_and_flags() {
        let p = parse_pat(serde_json::json!({
            "connected": false, "provisioned": false, "key_error": false,
            "auth_mode": "pat", "pat_configured": true, "pat_login": "octocat",
            "pat_invalid": true, "pat_stale": true
        }));
        assert_eq!(p.mode, GithubAuthMode::Pat);
        assert!(p.configured);
        assert_eq!(p.login.as_deref(), Some("octocat"));
        assert!(p.invalid);
        assert!(p.stale);
        assert!(!p.key_error);
    }

    #[test]
    fn pat_configured_but_app_active_keeps_app_mode() {
        let p = parse_pat(serde_json::json!({
            "connected": true, "provisioned": true, "key_error": false,
            "auth_mode": "app", "pat_configured": true, "pat_login": "octocat"
        }));
        assert_eq!(p.mode, GithubAuthMode::App);
        assert!(p.configured);
        assert_eq!(p.login.as_deref(), Some("octocat"));
    }

    #[test]
    fn pat_key_error_carries_through() {
        let p = parse_pat(serde_json::json!({
            "connected": false, "provisioned": false, "key_error": false,
            "auth_mode": "pat", "pat_configured": true, "pat_key_error": true
        }));
        assert!(p.key_error);
        assert!(!p.invalid);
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
    fn no_app_is_not_provisioned() {
        let s = parse(serde_json::json!({
            "connected": false, "provisioned": false, "key_error": false
        }));
        assert_eq!(s, GithubAuthState::NotProvisioned);
    }

    #[test]
    fn app_unreachable_beats_stale_connected_row() {
        // The App is gone on GitHub: that wins over the last-known install.
        let s = parse(serde_json::json!({
            "connected": true, "provisioned": true, "key_error": false,
            "app_unreachable": true, "source": "manifest", "owner_login": "acme",
            "account_login": "acme", "bot_login": "saturn[bot]"
        }));
        assert_eq!(
            s,
            GithubAuthState::AppUnreachable {
                source: Some("manifest".into()),
                owner_login: Some("acme".into()),
            }
        );
    }

    #[test]
    fn candidates_map_to_pick_installation() {
        let s = parse(serde_json::json!({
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

    #[test]
    fn suspended_and_stale_carry_into_connected() {
        let s = parse(serde_json::json!({
            "connected": true, "provisioned": true, "key_error": false,
            "suspended": true, "stale": true,
            "account_login": "acme", "bot_login": "saturn[bot]",
            "repository_selection": "all"
        }));
        match s {
            GithubAuthState::Connected {
                suspended, stale, ..
            } => {
                assert!(suspended);
                assert!(stale);
            }
            other => panic!("expected Connected, got {other:?}"),
        }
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
                suspended: false,
                stale: false,
            }
        );
    }
}
