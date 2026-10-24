use super::state::*;
use crate::models::{GithubAuthMode, GithubAuthState};
use saturn_app_client::surfaces::settings::connections::*;

pub fn project(state: &State) -> ConnectionsData {
    let mut data = ConnectionsData {
        loaded: state.snapshot.is_some(),
        error: state.error.clone(),
        ..Default::default()
    };
    let Some(snapshot) = &state.snapshot else {
        return data;
    };
    data.selected_search = snapshot.search.selected.clone();
    data.search_status = state.status("search:selection");
    data.search = ["tavily", "exa"]
        .into_iter()
        .map(|id| {
            let status = snapshot.search.provider(id);
            SearchProviderView {
                id: id.into(),
                configured: status.set,
                removable: status.removable,
                key: state
                    .keys
                    .get(&format!("search:{id}"))
                    .cloned()
                    .unwrap_or_default(),
                status: state.status(&format!("search:{id}")),
            }
        })
        .collect();
    let github = &snapshot.github;
    let mut view = GithubView {
        mode: if github.pat.mode == GithubAuthMode::Pat {
            "pat"
        } else {
            "app"
        }
        .into(),
        configured: github.pat.configured,
        pat: state.keys.get("github:pat").cloned().unwrap_or_default(),
        org: state.organization.clone(),
        status: state.status("github:status"),
        pat_form: state.status("github:pat"),
        pool_status: state.status("github:pool"),
        ..Default::default()
    };
    view.pat_status = if github.pat.key_error {
        "Stored token cannot be decrypted; replace or remove it.".into()
    } else if github.pat.invalid {
        "GitHub rejected the stored token (invalid or revoked).".into()
    } else if github.pat.stale {
        "GitHub unreachable; last-known token status retained.".into()
    } else if github.pat.configured {
        format!("Stored token configured{}; status checked, not a guarantee of every repository permission.", github.pat.login.as_ref().map(|login| format!(" for {login}")).unwrap_or_default())
    } else {
        "No token stored.".into()
    };
    match &github.auth {
        GithubAuthState::Unknown => view.app_status = "App status unavailable.".into(),
        GithubAuthState::NotProvisioned => {
            view.app_status = "GitHub App setup required.".into();
            view.can_setup = true;
        }
        GithubAuthState::KeyError => {
            view.app_status = "Stored App key cannot be decrypted. Forget the local registration to re-provision.".into();
            view.can_forget = github.app_source.as_deref() == Some("manifest");
            if !view.can_forget {
                view.app_status = "Stored App key cannot be decrypted; deployment-managed registration must be repaired by the operator.".into();
            }
        }
        GithubAuthState::AppUnreachable {
            source,
            owner_login,
        } => {
            view.app_status = format!(
                "App missing or unreachable at GitHub{}.",
                owner_login
                    .as_ref()
                    .map(|owner| format!(" ({owner})"))
                    .unwrap_or_default()
            );
            view.can_forget = source.as_deref() == Some("manifest");
            if !view.can_forget {
                view.app_status.push_str(
                    " Deployment-configured App; ask the operator to repair its configuration.",
                );
            }
        }
        GithubAuthState::Provisioned {
            source,
            owner_login,
        } => {
            view.app_status = format!(
                "App registered{}; installation required.",
                owner_login
                    .as_ref()
                    .map(|owner| format!(" for {owner}"))
                    .unwrap_or_default()
            );
            view.can_install = true;
            view.can_forget = source.as_deref() == Some("manifest");
        }
        GithubAuthState::PickInstallation { candidates } => {
            view.app_status = "Choose a GitHub App installation.".into();
            view.can_install = true;
            view.installations = candidates
                .iter()
                .map(|candidate| InstallationView {
                    id: candidate.installation_id,
                    label: format!(
                        "{} ({})",
                        candidate.account_login,
                        candidate
                            .repository_selection
                            .as_deref()
                            .unwrap_or("unknown repository access")
                    ),
                    suspended: candidate.suspended,
                })
                .collect();
        }
        GithubAuthState::Connected {
            account,
            bot_login,
            repository_selection,
            connected_by,
            source,
            suspended,
            stale,
        } => {
            view.app_status = format!("Connected to {account}; bot {bot_login}; repository access: {repository_selection}{}{}{}.",
                if *suspended { "; suspended at GitHub" } else { "" }, if *stale { "; GitHub unreachable, last-known status" } else { "" },
                connected_by.as_ref().map(|user| format!("; connected by {}", user.display_name)).unwrap_or_default());
            view.can_install = true;
            view.can_disconnect = true;
            view.can_forget = source.as_deref() == Some("manifest");
        }
    }
    view.pool_loaded = state.pool.canonical.is_some();
    view.pool_error = state.pool.error.clone();
    view.pool_status.pending |= state.pool.loading;
    if let Some(pool) = &state.pool.canonical {
        view.pool_active = pool.selection_active;
        view.repositories = pool
            .repositories
            .iter()
            .map(|repo| RepositoryView {
                id: repo.id,
                label: repo.full_name.clone(),
                selected: state.pool.selected.contains(&repo.id),
            })
            .collect();
    }
    data.github = view;
    let mut grouped = std::collections::BTreeMap::<(String, String), HostGrantView>::new();
    for grant in &snapshot.hosts {
        let row = grouped
            .entry((grant.host.clone(), grant.agent_id.clone()))
            .or_insert_with(|| HostGrantView {
                target: host_target(&grant.agent_id, &grant.host),
                agent_id: grant.agent_id.clone(),
                agent_label: grant.agent_title.clone(),
                host: grant.host.clone(),
                granted: crate::helpers::format::format_local_datetime(grant.granted_at as f64),
                status: state.status(&host_target(&grant.agent_id, &grant.host)),
                ..Default::default()
            });
        row.addresses.push(grant.ip.clone());
    }
    data.hosts = grouped.into_values().collect();
    data
}
