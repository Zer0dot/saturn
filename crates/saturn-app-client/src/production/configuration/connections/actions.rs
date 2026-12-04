use super::super::providers::actions::confirm;
use super::state::{host_target, mcp_target, pool_selection};
use super::*;
use crate::models::GithubAuthState;
use crate::net::api::GithubPoolMode;

fn target(action: &ConnectionIntent) -> Option<String> {
    use ConnectionIntent::*;
    Some(match action {
        SaveSearch(id) | RemoveSearch(id) if ["tavily", "exa"].contains(&id.as_str()) => {
            format!("search:{id}")
        }
        SelectSearch(_) => "search:selection".into(),
        SavePat | RemovePat => "github:pat".into(),
        SavePool => "github:pool".into(),
        Mode(_) | SelectInstallation(_) | Disconnect | ForgetApp => "github:status".into(),
        RevokeHost(agent, host) => host_target(agent, host),
        RemoveMcpCommand(path) => mcp_target(path),
        _ => return None,
    })
}
impl Context {
    pub(super) fn action(mut self, action: ConnectionIntent) {
        if !self.live() || self.state.peek().loading {
            return;
        }
        let Some(target) = target(&action) else {
            return;
        };
        use ConnectionIntent::*;
        let message = match &action {
            RemoveSearch(_) => Some("Remove Saturn's stored search key? A deployment-supplied key may remain effective, and Saturn's existing resolver may select another configured provider. This does not revoke the key upstream."),
            RevokeHost(_, _) => Some("Revoke all pinned addresses for this host on this agent? Other agents are unchanged; subsequent requests are affected, not already-running requests."),
            RemoveMcpCommand(_) => Some("Remove this binary from the MCP allowlist? New integrations can no longer use it, and servers using it refuse to start again after their next restart."),
            _ => None,
        };
        if message.is_some_and(|message| !confirm(message)) || !self.live() {
            return;
        }
        let Some(ticket) = self.state.write().guards.begin(&target) else {
            return;
        };
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        spawn(async move {
            if !self.current(&expected, &target, ticket) {
                return;
            }
            let result = self.perform(action, &expected, &target, ticket).await;
            if !self.current(&expected, &target, ticket) {
                return;
            }
            match result {
                Ok(note) => {
                    let fresh = self.fetch(false).await;
                    if !self.current(&expected, &target, ticket) {
                        return;
                    }
                    let pool = if target == "github:pool" {
                        Some(api::fetch_github_repositories().await)
                    } else {
                        None
                    };
                    if !self.current(&expected, &target, ticket) {
                        return;
                    }
                    let reload_pool =
                        target == "github:status" && fresh.as_ref().is_ok_and(super::connected);
                    let mut state = self.state;
                    let mut state = state.write();
                    match (fresh, pool) {
                        (Ok(fresh), Some(Ok(pool))) => {
                            state.snapshot = Some(fresh);
                            state.pool.selected = pool_selection(&pool);
                            state.pool.mode = Some(pool.mode);
                            state.pool.baseline = Some(pool.clone());
                            state.pool.canonical = Some(pool);
                            state.pool.error = None;
                            state.guards.finish(&target, ticket, Ok(note));
                        }
                        (Ok(fresh), None) => {
                            state.snapshot = Some(fresh);
                            state.keys.remove(&target);
                            state.guards.finish(&target, ticket, Ok(note));
                        }
                        _ => {
                            state.guards.finish(&target, ticket, Err("Request may have applied, but canonical refresh failed. Draft retained; reload to reconcile before retrying.".into()));
                        }
                    }
                    drop(state);
                    // A new installation or source changes which repositories are listed.
                    if reload_pool {
                        self.load_pool();
                    }
                }
                Err(error) => {
                    self.state
                        .write()
                        .guards
                        .finish(&target, ticket, Err(error));
                }
            }
        });
    }
    async fn perform(
        self,
        action: ConnectionIntent,
        expected: &SectionSession,
        target: &str,
        ticket: u64,
    ) -> Result<String, String> {
        let fresh = self.fetch(false).await.map_err(|_| {
            "Preflight refresh failed. No mutation sent; draft retained.".to_string()
        })?;
        if !self.current(expected, target, ticket) {
            return Err("Session or target changed.".into());
        }
        let draft = {
            let state = self.state.peek();
            State {
                keys: state
                    .keys
                    .get(target)
                    .map(|key| [(target.to_string(), key.clone())].into_iter().collect())
                    .unwrap_or_default(),
                pool: if matches!(&action, ConnectionIntent::SavePool) {
                    state.pool.clone()
                } else {
                    Default::default()
                },
                ..Default::default()
            }
        };
        let mut note = "Saved and refreshed from Saturn.".to_string();
        use ConnectionIntent::*;
        let result = match action {
            SaveSearch(id) => {
                let key = draft
                    .keys
                    .get(target)
                    .filter(|key| !key.trim().is_empty())
                    .ok_or("Enter a key.")?;
                note = "Search key saved; no search request or connectivity test was made.".into();
                api::set_web_search_key(&id, key).await
            }
            RemoveSearch(id) => {
                if !fresh.search.provider(&id).removable {
                    return Err(
                        "This key is not removable here; deployment configuration may supply it."
                            .into(),
                    );
                }
                note = "Stored key removed; effective provider state refreshed.".into();
                api::delete_web_search_key(&id).await
            }
            SelectSearch(id) => {
                if !["tavily", "exa"].contains(&id.as_str()) || !fresh.search.provider(&id).set {
                    return Err("Choose a configured search provider.".into());
                }
                api::select_web_search_provider(&id).await
            }
            Mode(mode) => {
                if !["app", "pat"].contains(&mode.as_str()) {
                    return Err("Choose App or PAT.".into());
                }
                api::post_github_auth_mode(&mode).await
            }
            SavePat => {
                let key = draft
                    .keys
                    .get("github:pat")
                    .filter(|key| !key.trim().is_empty())
                    .ok_or("Enter a personal access token.")?;
                note = "Token accepted by GitHub and saved; individual repository permissions can still differ.".into();
                api::put_github_pat(key.clone()).await
            }
            RemovePat => api::delete_github_pat().await,
            SelectInstallation(id) => {
                if !matches!(&fresh.github.auth, GithubAuthState::PickInstallation { candidates } if candidates.iter().any(|candidate| candidate.installation_id == id && !candidate.suspended))
                {
                    return Err(
                        "Installation is no longer selectable; refresh GitHub status.".into(),
                    );
                }
                api::post_github_select_installation(id).await
            }
            Disconnect => {
                if !matches!(fresh.github.auth, GithubAuthState::Connected { .. }) {
                    return Err("No connected installation to uninstall.".into());
                }
                note = "Installation uninstalled from GitHub; status refreshed.".into();
                api::post_github_disconnect().await
            }
            ForgetApp => {
                let permitted = match &fresh.github.auth {
                    GithubAuthState::KeyError => {
                        fresh.github.app_source.as_deref() == Some("manifest")
                    }
                    GithubAuthState::AppUnreachable { source, .. }
                    | GithubAuthState::Provisioned { source, .. }
                    | GithubAuthState::Connected { source, .. } => {
                        source.as_deref() == Some("manifest")
                    }
                    _ => false,
                };
                if !permitted {
                    return Err("Deployment-managed or unavailable App registration cannot be forgotten here.".into());
                }
                note = "Local App registration forgotten; remote App was not deleted.".into();
                api::post_github_app_deprovision().await
            }
            SavePool => {
                let mode = draft.pool.mode.ok_or("Repositories have not loaded.")?;
                if mode == GithubPoolMode::Selected && draft.pool.selected.is_empty() {
                    return Err("Select at least one repository, or choose All.".into());
                }
                let current = api::fetch_github_repositories().await.map_err(|_| {
                    "Could not refresh repository pool; draft retained.".to_string()
                })?;
                if !self.current(expected, target, ticket) {
                    return Err("Session or target changed.".into());
                }
                if draft.pool.baseline.as_ref().is_none_or(|baseline| {
                    baseline.mode != current.mode
                        || pool_selection(baseline) != pool_selection(&current)
                }) {
                    return Err("Repository pool changed since this draft. Reload before applying; draft retained.".into());
                }
                match mode {
                    GithubPoolMode::All => api::put_github_pool(Vec::new()).await,
                    GithubPoolMode::None => api::delete_github_pool().await,
                    GithubPoolMode::Selected => {
                        if !draft
                            .pool
                            .selected
                            .iter()
                            .all(|id| current.repositories.iter().any(|repo| repo.id == *id))
                        {
                            return Err(
                                "A selected repository is no longer installed. Reload the pool."
                                    .into(),
                            );
                        }
                        api::put_github_pool(draft.pool.selected.iter().copied().collect()).await
                    }
                }
            }
            RevokeHost(agent, host) => {
                if !fresh
                    .hosts
                    .iter()
                    .any(|grant| grant.agent_id == agent && grant.host == host)
                {
                    return Err("Grant no longer exists; refresh the list.".into());
                }
                note =
                    "Host access revoked for this agent; subsequent requests are affected.".into();
                api::revoke_host_grant(&agent, &host).await
            }
            RemoveMcpCommand(path) => {
                if !fresh.mcp_commands.iter().any(|cmd| cmd.path == path) {
                    return Err("Command no longer approved; refresh the list.".into());
                }
                note =
                    "Removed from the MCP allowlist; servers using it stop at their next restart."
                        .into();
                api::remove_mcp_command(&path).await
            }
            _ => return Err("Unsupported action.".into()),
        };
        result.map_err(|_| "Request failed or its outcome is uncertain. Draft retained; refresh or reload to reconcile. Existing credentials are not displayed.".to_string())?;
        Ok(note)
    }
}
