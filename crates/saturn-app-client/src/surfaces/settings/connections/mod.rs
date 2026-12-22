use super::providers::{Field, FormFeedback, FormStatus};
use super::split::{effective_selection, ListInspector, ListRow};
use crate::surfaces::shell::DelayedConfirmButton;
use crate::ui::{ActionButton, ButtonTone};
use dioxus::prelude::*;

#[derive(Clone, Default, PartialEq)]
pub struct SearchProviderView {
    pub id: String,
    pub configured: bool,
    pub removable: bool,
    pub key: String,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct InstallationView {
    pub id: i64,
    pub label: String,
    pub suspended: bool,
}
#[derive(Clone, Default, PartialEq)]
pub struct RepositoryView {
    pub id: i64,
    pub label: String,
    pub selected: bool,
}
#[derive(Clone, Default, PartialEq)]
pub struct GithubView {
    pub mode: String,
    /// One line: "Connected to acme as saturn-acme[bot] · by Alice".
    pub app_status: String,
    /// Short PAT state: "None stored", "Stored · octocat", ….
    pub pat_status: String,
    pub configured: bool,
    /// An installation is connected, so the repository pool applies.
    pub connected: bool,
    pub can_setup: bool,
    pub can_install: bool,
    pub can_disconnect: bool,
    pub can_forget: bool,
    pub org: String,
    pub pat: String,
    pub installations: Vec<InstallationView>,
    pub repositories: Vec<RepositoryView>,
    pub pool_loaded: bool,
    pub pool_error: Option<String>,
    /// The staged mode: saved, or as changed and not yet applied.
    pub pool_mode: GithubPoolMode,
    /// What the viewer may change.
    pub can: GithubCapabilities,
    pub status: FormStatus,
    pub pat_form: FormStatus,
    pub pool_status: FormStatus,
}
/// What of the GitHub setup the viewer may change, one flag per action;
/// absent flags deny except `grant_repo`, which can be unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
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
    /// May install from the default canvas: gates the link there from
    /// other canvases, where `install` itself is always false.
    pub install_default: bool,
    /// May approve an agent's repository request.
    pub grant_repo: Option<bool>,
}
/// Which repositories the canvas's App repo pool opens to its agents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GithubPoolMode {
    /// Every installed repository.
    All,
    /// The repositories flagged as in the pool.
    Selected,
    /// None beyond each agent's own grants.
    #[default]
    None,
}
#[derive(Clone, Default, PartialEq)]
pub struct HostGrantView {
    pub target: String,
    pub agent_id: String,
    pub agent_label: String,
    pub host: String,
    pub addresses: Vec<String>,
    pub granted: String,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct McpCommandView {
    pub path: String,
    pub added: String,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct ConnectionsData {
    pub loaded: bool,
    pub error: Option<String>,
    pub search: Vec<SearchProviderView>,
    pub selected_search: Option<String>,
    pub search_status: FormStatus,
    pub github: GithubView,
    pub hosts: Vec<HostGrantView>,
    pub mcp_commands: Vec<McpCommandView>,
}
#[derive(Clone, PartialEq)]
pub enum ConnectionIntent {
    Reload,
    SearchKey(String, String),
    SaveSearch(String),
    RemoveSearch(String),
    SelectSearch(String),
    Mode(String),
    Pat(String),
    SavePat,
    RemovePat,
    Organization(String),
    SelectInstallation(i64),
    Disconnect,
    ForgetApp,
    LoadRepositories,
    ToggleRepository(i64, bool),
    /// Stage the pool's mode; applied with `SavePool`.
    PoolMode(GithubPoolMode),
    SavePool,
    RevokeHost(String, String),
    RemoveMcpCommand(String),
    Discard(String),
}

#[component]
pub fn ConnectionsView(
    data: ConnectionsData,
    on_intent: EventHandler<ConnectionIntent>,
    /// Row selected on first render (`search:<id>`, `github`, `host:<target>`).
    #[props(default)]
    initial: Option<String>,
) -> Element {
    let mut selected = use_signal(move || initial);
    let mut query = use_signal(String::new);
    let more = use_signal(|| false);
    let needle = query().trim().to_lowercase();
    let mut rows: Vec<ListRow> = data
        .search
        .iter()
        .map(|provider| {
            let source = if !provider.configured {
                "Not configured"
            } else if provider.removable {
                "Stored key"
            } else {
                "Deployment key"
            };
            let active = if data.selected_search.as_deref() == Some(provider.id.as_str()) {
                " · Active"
            } else {
                ""
            };
            let mark = provider.id.chars().next().map(String::from);
            row(
                format!("search:{}", provider.id),
                &provider.id,
                format!("Web search · {source}{active}"),
                mark.unwrap_or_default(),
            )
        })
        .collect();
    let source = if data.github.mode == "pat" {
        "Personal access token"
    } else {
        "GitHub App"
    };
    let github_status = format!("{source} · {}", data.github.app_status);
    rows.push(row("github", "GitHub", github_status, "GH"));
    rows.extend(data.hosts.iter().map(|grant| {
        let status = format!("Private host · {}", grant.agent_label);
        row(format!("host:{}", grant.target), &grant.host, status, "H")
    }));
    if data.hosts.is_empty() {
        rows.push(row("hosts", "Private hosts", "No active grants", "H"));
    }
    rows.extend(data.mcp_commands.iter().map(|cmd| {
        let name = cmd.path.rsplit('/').next().filter(|n| !n.is_empty());
        let id = format!("mcp:{}", cmd.path);
        row(id, name.unwrap_or(&cmd.path), "MCP command · Approved", "M")
    }));
    if data.mcp_commands.is_empty() {
        rows.push(row("mcp-commands", "MCP commands", "None approved", "M"));
    }
    rows.retain(|row| {
        needle.is_empty()
            || row.name.to_lowercase().contains(&needle)
            || row.status.to_lowercase().contains(&needle)
    });
    let current = effective_selection(&rows, selected().as_deref()).unwrap_or_default();
    let search_item = current
        .strip_prefix("search:")
        .and_then(|id| data.search.iter().find(|provider| provider.id == id))
        .cloned();
    let host_item = current
        .strip_prefix("host:")
        .and_then(|target| data.hosts.iter().find(|grant| grant.target == target))
        .cloned();
    let mcp_item = current
        .strip_prefix("mcp:")
        .and_then(|path| data.mcp_commands.iter().find(|cmd| cmd.path == path))
        .cloned();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        document::Stylesheet { href: asset!("/assets/ui-connections.css") }
        div { class: "connections-settings", "data-testid": "settings-connections",
            if let Some(error) = data.error { p { class: "ui-error", role: "alert", "{error}" } }
            if !data.loaded {
                p { role: "status", "Loading connections…" }
                ActionButton { label: "Refresh connections", onclick: move |_| on_intent.call(ConnectionIntent::Reload) }
            }
            else {
                ListInspector { id: "settings-connections-list", label: "Connections", rows, selected: Some(current.clone()), empty: "No matching connections",
                    on_select: move |id| selected.set(Some(id)),
                    toolbar: rsx! {
                        input { class: "settings-input", r#type: "search", aria_label: "Search connections", placeholder: "Search",
                            value: query(), oninput: move |event| query.set(event.value()) }
                        ActionButton { label: "Refresh connections", onclick: move |_| on_intent.call(ConnectionIntent::Reload) }
                    },
                    inspector: rsx! {
                        if let Some(provider) = search_item {
                            section { class: "provider-card", id: "settings-search-provider", key: "{provider.id}", h3 { "{provider.id}" }
                                p { class: "settings-help", "Keys are write-only. Configured does not mean verified; selecting a provider does not send a test search." }
                                label { class: "provider-field", "Active search provider"
                                    select { class: "settings-input", value: data.selected_search.clone().unwrap_or_default(), disabled: data.search_status.pending,
                                        onchange: move |event| on_intent.call(ConnectionIntent::SelectSearch(event.value())),
                                        if data.selected_search.is_none() { option { value: "", disabled: true, "No provider configured" } }
                                        for provider in data.search.iter().filter(|provider| provider.configured) {
                                            option { value: provider.id.clone(), "{provider.id}" }
                                        }
                                    }
                                }
                                FormFeedback { status: data.search_status.clone() }
                                div { class: "connection-secret",
                                    p { class: "settings-help", if !provider.configured { "Not configured" }
                                        else if provider.removable { "Stored key configured" } else { "Deployment-supplied key configured; cannot remove here" } }
                                    Field { id: format!("search-key-{}", provider.id), label: "New API key", secret: true, value: provider.key.clone(), disabled: provider.status.pending,
                                        oninput: { let id = provider.id.clone(); move |value| on_intent.call(ConnectionIntent::SearchKey(id.clone(), value)) } }
                                    div { class: "ui-actions",
                                        ActionButton { label: "Apply search key", disabled: provider.key.trim().is_empty(), busy: provider.status.pending,
                                            onclick: { let id = provider.id.clone(); move |_| on_intent.call(ConnectionIntent::SaveSearch(id.clone())) } }
                                        ActionButton { label: "Discard key draft", disabled: provider.status.pending || !provider.status.dirty,
                                            onclick: { let id = provider.id.clone(); move |_| on_intent.call(ConnectionIntent::Discard(format!("search:{id}"))) } }
                                        if provider.removable {
                                            ActionButton { label: "Remove stored search key…", tone: ButtonTone::Danger, disabled: provider.status.pending,
                                                onclick: { let id = provider.id.clone(); move |_| on_intent.call(ConnectionIntent::RemoveSearch(id.clone())) } }
                                        }
                                    }
                                    FormFeedback { status: provider.status.clone() }
                                }
                            }
                        } else if current == "github" {
                            {github_card(data.github.clone(), more, on_intent)}
                        } else if let Some(grant) = host_item {
                            section { class: "provider-card", id: "settings-private-hosts", key: "{grant.target}", h3 { "{grant.host}" }
                                p { class: "settings-help", "{HOSTS_HELP}" }
                                div { class: "connection-grant",
                                    p { "{grant.agent_label} · {grant.agent_id}" }
                                    p { "Approved addresses: " {grant.addresses.join(", ")} }
                                    p { "Granted: {grant.granted}" }
                                    ActionButton { label: "Revoke agent's host access…", tone: ButtonTone::Danger, busy: grant.status.pending,
                                        onclick: { let agent = grant.agent_id.clone(); let host = grant.host.clone(); move |_| on_intent.call(ConnectionIntent::RevokeHost(agent.clone(), host.clone())) } }
                                    FormFeedback { status: grant.status.clone() }
                                }
                            }
                        } else if let Some(cmd) = mcp_item {
                            section { class: "provider-card", id: "settings-mcp-commands", key: "{cmd.path}", h3 { "{cmd.path}" }
                                p { class: "settings-help", "{MCP_HELP}" }
                                div { class: "connection-grant",
                                    p { "Approved: {cmd.added}" }
                                    ActionButton { label: "Remove from MCP allowlist…", tone: ButtonTone::Danger, busy: cmd.status.pending,
                                        onclick: { let path = cmd.path.clone(); move |_| on_intent.call(ConnectionIntent::RemoveMcpCommand(path.clone())) } }
                                    FormFeedback { status: cmd.status.clone() }
                                }
                            }
                        } else if current == "mcp-commands" {
                            section { class: "provider-card", id: "settings-mcp-commands", h3 { "MCP commands" }
                                p { class: "settings-help", "{MCP_HELP}" }
                                p { "None approved." }
                            }
                        } else if current == "hosts" {
                            section { class: "provider-card", id: "settings-private-hosts", h3 { "Private-host access" }
                                p { class: "settings-help", "{HOSTS_HELP}" }
                                p { "No active grants." }
                            }
                        }
                    },
                }
            }
        }
    }
}

const HOSTS_HELP: &str = "Grants are per agent, host and pinned address. Revoking removes all addresses for this host on that agent, affecting subsequent requests; other agents are unchanged.";
const MCP_HELP: &str = "Approved in chat when an agent asked to run this binary as an MCP server. Removing it blocks new integrations; servers using it keep running until they restart, then refuse to start.";

fn row(
    id: impl Into<String>,
    name: impl Into<String>,
    status: impl Into<String>,
    mark: impl Into<String>,
) -> ListRow {
    ListRow {
        id: id.into(),
        name: name.into(),
        status: status.into(),
        mark: mark.into(),
        ..Default::default()
    }
}

const POOL_MODES: [(GithubPoolMode, &str); 3] = [
    (GithubPoolMode::All, "All"),
    (GithubPoolMode::Selected, "Selected"),
    (GithubPoolMode::None, "None"),
];

/// Repositories, Connection and Personal access token, each a heading row,
/// a body and a footer; every button sits at the right of a heading or
/// footer row.
fn github_card(
    github: GithubView,
    mut more: Signal<bool>,
    on_intent: EventHandler<ConnectionIntent>,
) -> Element {
    let api = crate::canvas::ApiBase;
    // GitHub's callbacks are registered for the default canvas only.
    let github_connect = crate::canvas::is_default();
    let org_valid = github
        .org
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-');
    let setup_href = if github.org.is_empty() {
        format!("{api}/auth/github/app/new")
    } else {
        format!("{api}/auth/github/app/new?owner={}", github.org)
    };
    let can = github.can;
    let pool = github.pool_status.clone();
    let pool_locked = pool.pending || !can.pool_edit || !github.pool_loaded;
    let picks_locked = pool_locked || github.pool_mode != GithubPoolMode::Selected;
    let pool_apply = !pool_locked
        && pool.dirty
        && (github.pool_mode != GithubPoolMode::Selected
            || github.repositories.iter().any(|repo| repo.selected));
    let status = github.status.clone();
    let status_shown = status.pending || status.error.is_some() || status.note.is_some();
    let uninstall = github.can_disconnect && can.disconnect && !status.pending;
    let forget = github.can_forget && can.forget_app && !status.pending;
    let connection_actions = (if github_connect {
        github.can_install
    } else {
        github.can_setup || github.can_install
    }) || github.can_disconnect
        || github.can_forget;
    let pat = github.pat_form.clone();
    rsx! {
        section { class: "provider-card", id: "settings-github", aria_label: "GitHub",
            if github.connected {
                section { class: "github-section", id: "github-repositories",
                    div { class: "github-row",
                        h4 { "Repositories" }
                        div { class: "ladder-effort github-segments", role: "radiogroup", aria_label: "Repository access",
                            for (mode, name) in POOL_MODES {
                                label { class: "ladder-seg", key: "{name}",
                                    input { r#type: "radio", name: "github-pool-mode", value: "{name}",
                                        checked: github.pool_mode == mode, disabled: pool_locked,
                                        onchange: move |_| on_intent.call(ConnectionIntent::PoolMode(mode)) }
                                    span { "{name}" }
                                }
                            }
                        }
                    }
                    if let Some(error) = github.pool_error.clone() {
                        div { class: "github-row",
                            p { role: "alert", class: "ui-error", "{error}" }
                            ActionButton { label: "Retry", disabled: pool.pending,
                                aria_label: "Retry loading repositories".to_string(),
                                onclick: move |_| on_intent.call(ConnectionIntent::LoadRepositories) }
                        }
                    } else if !github.pool_loaded {
                        p { role: "status", class: "ui-secondary", "Loading repositories…" }
                    }
                    if github.pool_loaded {
                        div { class: "github-repos",
                            for repo in github.repositories.iter().cloned() {
                                label { class: "provider-discovered", key: "{repo.id}", "data-locked": picks_locked.to_string(),
                                    input { r#type: "checkbox", disabled: picks_locked,
                                        checked: match github.pool_mode { GithubPoolMode::All => true, GithubPoolMode::None => false, GithubPoolMode::Selected => repo.selected },
                                        onchange: move |event| on_intent.call(ConnectionIntent::ToggleRepository(repo.id, event.checked())) }
                                    "{repo.label}"
                                }
                            }
                        }
                    }
                    div { class: "github-row",
                        FormFeedback { status: pool.clone() }
                        div { class: "ui-actions github-pool-actions",
                            ActionButton { label: "Discard", aria_label: "Discard repository changes".to_string(),
                                disabled: pool.pending || !can.pool_edit || !pool.dirty,
                                onclick: move |_| on_intent.call(ConnectionIntent::Discard("github:pool".into())) }
                            match github.pool_mode {
                                GithubPoolMode::Selected => rsx! {
                                    ActionButton { label: "Apply", aria_label: "Apply repositories".to_string(), tone: ButtonTone::Primary,
                                        busy: pool.pending, disabled: !pool_apply,
                                        onclick: move |_| on_intent.call(ConnectionIntent::SavePool) }
                                },
                                GithubPoolMode::All => rsx! {
                                    DelayedConfirmButton { identity: "github:pool:all", label: "Apply", aria_label: "Apply repositories".to_string(),
                                        tone: ButtonTone::Primary, disabled: !pool_apply,
                                        description: "Open every installed repository to this canvas's agents.",
                                        on_confirm: move |_| on_intent.call(ConnectionIntent::SavePool) }
                                },
                                GithubPoolMode::None => rsx! {
                                    DelayedConfirmButton { identity: "github:pool:none", label: "Apply", aria_label: "Apply repositories".to_string(),
                                        disabled: !pool_apply,
                                        description: "Agents keep only repositories granted to them.",
                                        on_confirm: move |_| on_intent.call(ConnectionIntent::SavePool) }
                                },
                            }
                        }
                    }
                }
            }
            section { class: "github-section", id: "github-connection",
                div { class: "github-row",
                    h4 { "Connection" }
                    div { class: "ladder-effort github-segments", role: "radiogroup", aria_label: "Active GitHub source",
                        for (mode, name) in [("app", "App"), ("pat", "PAT")] {
                            label { class: "ladder-seg", key: "{mode}",
                                input { r#type: "radio", name: "github-source", value: mode, checked: github.mode == mode,
                                    disabled: status.pending || !can.pat_mode || (mode == "pat" && !github.configured && github.mode != "pat"),
                                    onchange: move |_| on_intent.call(ConnectionIntent::Mode(mode.into())) }
                                span { "{name}" }
                            }
                        }
                    }
                }
                p { class: "connection-state", "{github.app_status}" }
                if connection_actions {
                    div { class: "github-row github-actions-row",
                        div { class: "ui-actions",
                            if !github_connect && (github.can_setup || github.can_install) {
                                if can.install_default { a { class: "ui-button", href: crate::canvas::default_canvas_url(), "Connect or change GitHub globally ↗" } }
                                else { ActionButton { label: "Connect or change GitHub globally ↗", disabled: true, onclick: |_| {} } }
                            }
                            if github_connect && github.can_install {
                                if can.install { a { class: "ui-button", href: "{api}/auth/github/start", target: "_blank", rel: "noopener noreferrer",
                                    aria_label: "Install / reconnect GitHub App", "Install / reconnect App" } }
                                else { ActionButton { label: "Install / reconnect App", aria_label: "Install / reconnect GitHub App".to_string(), disabled: true, onclick: |_| {} } }
                            }
                            if github.can_disconnect || github.can_forget {
                                div { class: "github-more",
                                    onkeydown: move |event: KeyboardEvent| {
                                        if event.key() == Key::Escape && *more.peek() {
                                            // Escape dismisses the menu, not the native Settings dialog.
                                            event.prevent_default();
                                            event.stop_propagation();
                                            more.set(false);
                                        }
                                    },
                                    button { class: "ui-icon-button", r#type: "button", aria_label: "More GitHub actions", aria_haspopup: "menu",
                                        aria_expanded: more().to_string(), disabled: !uninstall && !forget,
                                        onclick: move |_| { let open = more(); more.set(!open); }, "⋯" }
                                    if more() {
                                        div { class: "ui-shell-menu-dismiss github-more-dismiss", aria_hidden: "true", onpointerdown: move |_| more.set(false) }
                                        div { class: "ui-shell-agent-menu github-more-menu", role: "menu", aria_label: "More GitHub actions",
                                            if github.can_disconnect {
                                                DelayedConfirmButton { identity: "github:uninstall", label: "Uninstall from GitHub", menu: true, disabled: !uninstall,
                                                    aria_label: "Uninstall installation from GitHub".to_string(),
                                                    description: "Removes repository access through this installation on GitHub.",
                                                    on_confirm: move |_| { more.set(false); on_intent.call(ConnectionIntent::Disconnect) } }
                                            }
                                            if github.can_forget {
                                                DelayedConfirmButton { identity: "github:forget", label: "Forget App", menu: true, disabled: !forget,
                                                    aria_label: "Forget local App registration".to_string(),
                                                    description: "Removes Saturn's registration; the App stays on GitHub.",
                                                    on_confirm: move |_| { more.set(false); on_intent.call(ConnectionIntent::ForgetApp) } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for installation in github.installations.clone() {
                    div { class: "github-row connection-installation", key: "{installation.id}",
                        span { "{installation.label}" }
                        div { class: "ui-actions",
                            if installation.suspended { span { class: "settings-badge", "Suspended" } }
                            ActionButton { label: "Use", aria_label: format!("Use installation {}", installation.label),
                                disabled: installation.suspended || status.pending || !can.select_installation,
                                onclick: move |_| on_intent.call(ConnectionIntent::SelectInstallation(installation.id)) }
                        }
                    }
                }
                if github_connect && github.can_setup {
                    Field { id: "github-organization", label: "Organization (optional)", value: github.org.clone(), disabled: !can.install,
                        oninput: move |value| on_intent.call(ConnectionIntent::Organization(value)) }
                    if !org_valid { p { class: "ui-error", "Use letters, numbers and hyphens for an organization login." } }
                }
                if status_shown || (github_connect && github.can_setup) {
                    div { class: "github-row",
                        FormFeedback { status: status.clone() }
                        if github_connect && github.can_setup {
                            div { class: "ui-actions",
                                if can.install && org_valid { a { class: "ui-button ui-button-primary", href: setup_href, target: "_blank", rel: "noopener noreferrer",
                                    aria_label: "Set up GitHub App (opens GitHub)", "Set up App" } }
                                else { ActionButton { label: "Set up App", aria_label: "Set up GitHub App (opens GitHub)".to_string(), tone: ButtonTone::Primary, disabled: true, onclick: |_| {} } }
                            }
                        }
                    }
                }
            }
            section { class: "github-section", id: "github-token",
                div { class: "github-row",
                    h4 { "Personal access token" }
                    div { class: "ui-actions",
                        span { class: "settings-badge", "{github.pat_status}" }
                        if github_connect {
                            DelayedConfirmButton { identity: "github:pat:remove", label: "Remove", aria_label: "Remove stored PAT".to_string(),
                                disabled: !github.configured || pat.pending || !can.pat_remove,
                                description: "Removes the token from Saturn; it is not revoked on GitHub.",
                                on_confirm: move |_| on_intent.call(ConnectionIntent::RemovePat) }
                        }
                    }
                }
                // The PAT serves every canvas and is changed from the default
                // one; elsewhere the section shows its state only.
                if github_connect {
                    Field { id: "github-pat", label: "New token", secret: true, value: github.pat.clone(), disabled: pat.pending || !can.pat_save,
                        oninput: move |value| on_intent.call(ConnectionIntent::Pat(value)) }
                    div { class: "github-row",
                        FormFeedback { status: pat.clone() }
                        div { class: "ui-actions",
                            ActionButton { label: "Discard", aria_label: "Discard PAT".to_string(), disabled: pat.pending || !pat.dirty,
                                onclick: move |_| on_intent.call(ConnectionIntent::Discard("github:pat".into())) }
                            ActionButton { label: "Validate and apply", aria_label: "Validate and apply PAT".to_string(), tone: ButtonTone::Primary,
                                busy: pat.pending, disabled: github.pat.trim().is_empty() || !can.pat_save,
                                onclick: move |_| on_intent.call(ConnectionIntent::SavePat) }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
