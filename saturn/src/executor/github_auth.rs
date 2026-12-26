//! GitHub credential for an agent turn: the PAT, or an App installation
//! token scoped by this canvas's repo pool and the agent's own grants.

use crate::db::{self, RepoPoolMode, RepoScope};
use crate::github_app::{self, AppCreds, GithubAuth, GithubTokenCache};
use serde_json::{json, Value};

/// The GitHub access an agent has for one turn.
pub(crate) enum GithubAccess {
    Granted(GithubAuth),
    /// An App installation is connected, but neither this canvas's pool nor
    /// the agent's grants cover a repository.
    NoRepositories {
        account_login: String,
    },
    Unavailable,
    /// It could not be read or minted now, which says nothing about the access.
    Unknown,
}

impl GithubAccess {
    /// What the prompt states of it, for comparison; none when unknown.
    pub(super) fn fact(&self) -> Option<Value> {
        match self {
            GithubAccess::Granted(auth) => Some(json!({
                "account": auth.account_login, "bot": auth.bot_login,
                "pat": auth.pat, "repos": auth.effective_repos,
            })),
            GithubAccess::NoRepositories { account_login } => {
                Some(json!({ "account": account_login }))
            }
            GithubAccess::Unavailable => Some(Value::Null),
            GithubAccess::Unknown => None,
        }
    }

    pub(crate) fn auth(&self) -> Option<&GithubAuth> {
        match self {
            GithubAccess::Granted(auth) => Some(auth),
            _ => None,
        }
    }
}

/// The agent's GitHub credential, if any; see [`resolve_github_access`].
pub(crate) async fn resolve_github_auth(
    pool: &sqlx::SqlitePool,
    credential_key: &crate::credentials::CredentialKey,
    github_config: &crate::config::GithubConfig,
    token_cache: &GithubTokenCache,
    agent_id: &str,
) -> Option<GithubAuth> {
    resolve_github_access(pool, credential_key, github_config, token_cache, agent_id)
        .await
        .auth()
        .cloned()
}

/// Resolve the agent's GitHub access: an active PAT wins over the App;
/// otherwise mint (or reuse) an installation token for the whole
/// installation, or for this canvas's pool ∪ the agent's grants.
pub(crate) async fn resolve_github_access(
    pool: &sqlx::SqlitePool,
    credential_key: &crate::credentials::CredentialKey,
    github_config: &crate::config::GithubConfig,
    token_cache: &GithubTokenCache,
    agent_id: &str,
) -> GithubAccess {
    // A PAT can't be down-scoped. A read error or undecryptable PAT fails
    // closed: an App fallback would act as a different identity.
    let pat_row = match db::get_github_pat(pool).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "failed to read GitHub PAT; skipping GitHub auth");
            return GithubAccess::Unknown;
        }
    };
    if let Some(pat) = pat_row.filter(|pat| pat.active) {
        return match crate::credentials::decrypt(credential_key, &pat.enc_token) {
            Ok(token) => {
                let bot_email = match pat.user_id {
                    Some(id) => format!("{}+{}@users.noreply.github.com", id, pat.login),
                    None => format!("{}@users.noreply.github.com", pat.login),
                };
                GithubAccess::Granted(GithubAuth {
                    token,
                    account_login: pat.login.clone(),
                    bot_login: pat.login,
                    bot_email,
                    effective_repos: None,
                    pat: true,
                })
            }
            Err(_) => {
                tracing::warn!("GitHub PAT unreadable; skipping GitHub auth this turn");
                GithubAccess::Unknown
            }
        };
    }

    // No App = feature off; unreadable stored key degrades rather than mis-mints.
    let creds = match github_app::resolve_app_credentials(pool, github_config, credential_key).await
    {
        github_app::Resolve::Resolved(c) => c,
        github_app::Resolve::Unreadable => {
            tracing::warn!("GitHub App credentials unreadable; skipping GitHub auth this turn");
            return GithubAccess::Unknown;
        }
        github_app::Resolve::NotProvisioned => return GithubAccess::Unavailable,
    };
    let inst = match db::get_github_installation(pool).await {
        Ok(Some(inst)) => inst,
        Ok(None) => return GithubAccess::Unavailable,
        Err(e) => {
            tracing::warn!(error = %e, "failed to read GitHub installation; skipping GitHub auth");
            return GithubAccess::Unknown;
        }
    };
    let default_canvas = github_config.canvas_id == db::DEFAULT_CANVAS_ID;

    // A read failure must not widen App authority.
    let scope = async {
        let scope = db::get_repo_scope(pool, inst.installation_id, default_canvas).await?;
        agent_scope(pool, scope, agent_id).await
    };
    let (mut repo_ids, mut effective_repos) = match scope.await {
        Ok(Some(scope)) => scope,
        Ok(None) => {
            return GithubAccess::NoRepositories {
                account_login: inst.account_login,
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to read GitHub repo pool; skipping GitHub auth");
            return GithubAccess::Unknown;
        }
    };

    let mut minted = token_cache
        .get_or_mint(&creds, inst.installation_id, &repo_ids)
        .await;
    if let Err(e) = &minted {
        if !repo_ids.is_empty() && github_app::is_scope_rejection(e) {
            // A repository left the installation after it was added here.
            match heal_scope(pool, &creds, inst.installation_id, default_canvas, agent_id).await {
                Some(Some((ids, names))) if ids != repo_ids => {
                    (repo_ids, effective_repos) = (ids, names);
                    minted = token_cache
                        .get_or_mint(&creds, inst.installation_id, &repo_ids)
                        .await;
                }
                Some(None) => {
                    return GithubAccess::NoRepositories {
                        account_login: inst.account_login,
                    }
                }
                Some(Some(_)) | None => {}
            }
        }
    }
    let token = match minted {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "failed to mint GitHub installation token");
            return GithubAccess::Unknown;
        }
    };
    // Bot commit email: `{id}+{login}@users.noreply...`, slug-only if id unknown.
    let bot_email = match inst.bot_user_id {
        Some(id) => format!("{}+{}@users.noreply.github.com", id, inst.bot_login),
        None => format!("{}@users.noreply.github.com", inst.bot_login),
    };
    GithubAccess::Granted(GithubAuth {
        token,
        account_login: inst.account_login,
        bot_login: inst.bot_login,
        bot_email,
        effective_repos,
        pat: false,
    })
}

/// Repository ids to mint for (empty = whole installation) and the names
/// disclosed to the agent (`None` = whole installation).
type AgentScope = (Vec<i64>, Option<Vec<String>>);

/// The agent's scope; `None` when the pool and its grants cover nothing.
async fn agent_scope(
    pool: &sqlx::SqlitePool,
    scope: RepoScope,
    agent_id: &str,
) -> Result<Option<AgentScope>, sqlx::Error> {
    if scope.mode == RepoPoolMode::All {
        return Ok(Some((Vec::new(), None)));
    }
    let grants = db::get_agent_repo_extras(pool, agent_id).await?;
    let mut by_id = std::collections::BTreeMap::new();
    for repo in scope.repos.into_iter().chain(grants) {
        by_id.entry(repo.id).or_insert(repo.full_name);
    }
    if by_id.is_empty() {
        return Ok(None);
    }
    let ids = by_id.keys().copied().collect();
    Ok(Some((ids, Some(by_id.into_values().collect()))))
}

/// Prunes this canvas's pool and grants to the installation's repositories
/// and returns the agent's new scope; `None` if GitHub can't list them.
async fn heal_scope(
    pool: &sqlx::SqlitePool,
    creds: &AppCreds,
    installation_id: i64,
    default_canvas: bool,
    agent_id: &str,
) -> Option<Option<AgentScope>> {
    let universe = match github_app::list_installation_repositories(
        creds,
        installation_id,
        github_app::now_secs(),
    )
    .await
    {
        Ok(universe) => universe,
        Err(e) => {
            tracing::warn!(error = %e, "failed to list installed repositories after a rejected mint");
            return None;
        }
    };
    let ids: Vec<i64> = universe.iter().map(|repo| repo.id).collect();
    let healed = async {
        match db::prune_repo_scope(pool, installation_id, default_canvas, &ids).await? {
            Some(scope) => agent_scope(pool, scope, agent_id).await.map(Some),
            // Another installation was connected meanwhile; mint nothing for this one.
            None => Ok(None),
        }
    };
    healed.await.unwrap_or_else(|e: sqlx::Error| {
        tracing::warn!(error = %e, "failed to prune the GitHub repo pool");
        None
    })
}

#[cfg(test)]
mod tests;
