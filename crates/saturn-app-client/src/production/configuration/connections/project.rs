use super::state::*;
use crate::models::{GithubAuthMode, GithubAuthState};
use crate::net::api::{GithubCapabilities, GithubPoolMode};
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
        "Unreadable".into()
    } else if github.pat.invalid {
        "Rejected by GitHub".into()
    } else if github.pat.configured {
        let login = github
            .pat
            .login
            .as_ref()
            .map(|login| format!(" · {login}"))
            .unwrap_or_default();
        let stale = if github.pat.stale {
            " · unverified"
        } else {
            ""
        };
        format!("Stored{login}{stale}")
    } else {
        "None stored".into()
    };
    match &github.auth {
        GithubAuthState::Unknown => view.app_status = "Status unavailable".into(),
        GithubAuthState::NotProvisioned => {
            view.app_status = "Not set up".into();
            view.can_setup = true;
        }
        GithubAuthState::KeyError => {
            view.app_status = "App key unreadable".into();
            view.can_forget = github.app_source.as_deref() == Some("manifest");
            if !view.can_forget {
                view.app_status.push_str(" · deployment-managed");
            }
        }
        GithubAuthState::AppUnreachable {
            source,
            owner_login,
        } => {
            view.app_status = format!(
                "App unreachable on GitHub{}",
                owner_login
                    .as_ref()
                    .map(|owner| format!(" · {owner}"))
                    .unwrap_or_default()
            );
            view.can_forget = source.as_deref() == Some("manifest");
            if !view.can_forget {
                view.app_status.push_str(" · deployment-managed");
            }
        }
        GithubAuthState::Provisioned {
            source,
            owner_login,
        } => {
            view.app_status = format!(
                "Registered{} · not installed",
                owner_login
                    .as_ref()
                    .map(|owner| format!(" for {owner}"))
                    .unwrap_or_default()
            );
            view.can_install = true;
            view.can_forget = source.as_deref() == Some("manifest");
        }
        GithubAuthState::PickInstallation { candidates } => {
            view.app_status = "Choose an installation".into();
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
            connected_by,
            source,
            suspended,
            stale,
            ..
        } => {
            view.app_status = format!(
                "Connected to {account} as {bot_login}{}{}{}",
                connected_by
                    .as_ref()
                    .map(|user| format!(" · by {}", user.display_name))
                    .unwrap_or_default(),
                if *suspended {
                    " · suspended on GitHub"
                } else {
                    ""
                },
                if *stale { " · GitHub unreachable" } else { "" },
            );
            view.connected = true;
            view.can_install = true;
            view.can_disconnect = true;
            view.can_forget = source.as_deref() == Some("manifest");
        }
    }
    view.pool_loaded = state.pool.canonical.is_some();
    view.pool_error = state.pool.error.clone();
    view.pool_status.pending |= state.pool.loading;
    view.can = github_can(github.can);
    if let Some(pool) = &state.pool.canonical {
        view.pool_mode = match state.pool.mode.unwrap_or(pool.mode) {
            GithubPoolMode::All => PoolMode::All,
            GithubPoolMode::Selected => PoolMode::Selected,
            GithubPoolMode::None => PoolMode::None,
        };
        view.can.pool_edit = pool.can.pool_edit;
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
    data.mcp_commands = snapshot
        .mcp_commands
        .iter()
        .map(|cmd| McpCommandView {
            path: cmd.path.clone(),
            added: crate::helpers::format::format_local_datetime(cmd.added_at as f64),
            status: state.status(&mcp_target(&cmd.path)),
        })
        .collect();
    data
}

fn github_can(can: GithubCapabilities) -> GithubCan {
    GithubCan {
        install: can.install,
        pool_edit: can.pool_edit,
        select_installation: can.select_installation,
        disconnect: can.disconnect,
        forget_app: can.forget_app,
        pat_save: can.pat_save,
        pat_remove: can.pat_remove,
        pat_mode: can.pat_mode,
        install_default: can.install_default,
    }
}
