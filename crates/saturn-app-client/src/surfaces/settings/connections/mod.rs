use super::providers::{Field, FormFeedback, FormStatus};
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
    pub app_status: String,
    pub pat_status: String,
    pub configured: bool,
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
    pub pool_active: bool,
    pub status: FormStatus,
    pub pat_form: FormStatus,
    pub pool_status: FormStatus,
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
pub struct ConnectionsData {
    pub loaded: bool,
    pub error: Option<String>,
    pub search: Vec<SearchProviderView>,
    pub selected_search: Option<String>,
    pub search_status: FormStatus,
    pub github: GithubView,
    pub hosts: Vec<HostGrantView>,
}
#[derive(Clone, PartialEq)]
pub enum ConnectionIntent {
    Reload,
    SearchKey(String, String),
    SaveSearch(String),
    RemoveSearch(String),
    SelectSearch(String),
    GithubRefresh,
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
    SavePool,
    AllRepositories,
    RevokeHost(String, String),
    Discard(String),
}

#[component]
pub fn ConnectionsView(
    data: ConnectionsData,
    on_intent: EventHandler<ConnectionIntent>,
) -> Element {
    let org_valid = data.github.org.is_empty()
        || data
            .github
            .org
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    let setup_href: String = if data.github.org.is_empty() {
        "/api/v1/auth/github/app/new".into()
    } else {
        format!("/api/v1/auth/github/app/new?owner={}", data.github.org)
    };
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        document::Stylesheet { href: asset!("/assets/ui-connections.css") }
        div { class: "connections-settings", "data-testid": "settings-connections",
            div { class: "provider-heading", h2 { "Connections" }
                ActionButton { label: "Refresh connections", onclick: move |_| on_intent.call(ConnectionIntent::Reload) }
            }
            if let Some(error) = data.error { p { class: "ui-error", role: "alert", "{error}" } }
            if !data.loaded { p { role: "status", "Loading connections…" } }
            else {
                section { class: "provider-card", id: "settings-search-provider", h3 { "Web search" }
                    p { class: "settings-help", "Keys are write-only. Configured does not mean verified; selecting a provider does not send a test search." }
                    label { class: "provider-field", "Active provider"
                        select { class: "settings-input", value: data.selected_search.clone().unwrap_or_default(), disabled: data.search_status.pending,
                            onchange: move |event| on_intent.call(ConnectionIntent::SelectSearch(event.value())),
                            if data.selected_search.is_none() { option { value: "", disabled: true, "No provider configured" } }
                            for provider in data.search.iter().filter(|provider| provider.configured) {
                                option { value: provider.id.clone(), "{provider.id}" }
                            }
                        }
                    }
                    FormFeedback { status: data.search_status.clone() }
                    for provider in data.search {
                        div { class: "connection-secret", key: "{provider.id}", h4 { "{provider.id}" }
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
                }
                section { class: "provider-card", id: "settings-github", h3 { "GitHub" }
                    p { class: "settings-help", "App and PAT configurations coexist. Switching the active source preserves stored configuration. PAT permissions are not constrained by the App repository pool." }
                    label { class: "provider-field", "Active GitHub source"
                        select { class: "settings-input", value: data.github.mode, disabled: data.github.status.pending,
                            onchange: move |event| on_intent.call(ConnectionIntent::Mode(event.value())),
                            option { value: "app", "GitHub App" } option { value: "pat", "Personal access token" }
                        }
                    }
                    ActionButton { label: "Refresh GitHub status", busy: data.github.status.pending,
                        onclick: move |_| on_intent.call(ConnectionIntent::GithubRefresh) }
                    p { class: "connection-state", "{data.github.app_status}" }
                    FormFeedback { status: data.github.status.clone() }
                    if data.github.can_setup {
                        Field { id: "github-organization", label: "Organization login (blank for personal account)", value: data.github.org,
                            oninput: move |value| on_intent.call(ConnectionIntent::Organization(value)) }
                        if org_valid { a { class: "ui-button", href: setup_href, target: "_blank", rel: "noopener noreferrer", "Set up GitHub App (opens GitHub)" } }
                        else { p { class: "ui-error", "Use letters, numbers and hyphens for an organization login." } }
                    }
                    if data.github.can_install { a { class: "ui-button", href: "/api/v1/auth/github/start", target: "_blank", rel: "noopener noreferrer", "Install / reconnect GitHub App" } }
                    for installation in data.github.installations {
                        div { class: "connection-installation", key: "{installation.id}", span { "{installation.label}" }
                            if installation.suspended { span { "Suspended on GitHub" } }
                            ActionButton { label: "Use installation", disabled: installation.suspended || data.github.status.pending,
                                onclick: move |_| on_intent.call(ConnectionIntent::SelectInstallation(installation.id)) }
                        }
                    }
                    div { class: "ui-actions",
                        if data.github.can_disconnect {
                            ActionButton { label: "Uninstall installation from GitHub…", tone: ButtonTone::Danger, disabled: data.github.status.pending,
                                onclick: move |_| on_intent.call(ConnectionIntent::Disconnect) }
                        }
                        if data.github.can_forget {
                            ActionButton { label: "Forget local App registration…", tone: ButtonTone::Danger, disabled: data.github.status.pending,
                                onclick: move |_| on_intent.call(ConnectionIntent::ForgetApp) }
                        }
                    }
                    h4 { "Personal access token" }
                    p { class: "connection-state", "{data.github.pat_status}" }
                    Field { id: "github-pat", label: "New personal access token", secret: true, value: data.github.pat.clone(), disabled: data.github.pat_form.pending,
                        oninput: move |value| on_intent.call(ConnectionIntent::Pat(value)) }
                    p { class: "settings-help", "Apply validates with GitHub. A failed replacement keeps the existing token. Removing it here does not revoke it on GitHub." }
                    div { class: "ui-actions",
                        ActionButton { label: "Validate and apply PAT", busy: data.github.pat_form.pending, disabled: data.github.pat.trim().is_empty(),
                            onclick: move |_| on_intent.call(ConnectionIntent::SavePat) }
                        ActionButton { label: "Cancel PAT replacement", disabled: data.github.pat_form.pending || !data.github.pat_form.dirty,
                            onclick: move |_| on_intent.call(ConnectionIntent::Discard("github:pat".into())) }
                        if data.github.configured {
                            ActionButton { label: "Remove stored PAT…", tone: ButtonTone::Danger, disabled: data.github.pat_form.pending,
                                onclick: move |_| on_intent.call(ConnectionIntent::RemovePat) }
                        }
                    }
                    FormFeedback { status: data.github.pat_form.clone() }
                    h4 { "App repository pool" }
                    p { class: "settings-help", "Applies only to App access. Choose All explicitly, or save a nonempty selected subset." }
                    ActionButton { label: "Load installed repositories", busy: data.github.pool_status.pending,
                        onclick: move |_| on_intent.call(ConnectionIntent::LoadRepositories) }
                    if let Some(error) = data.github.pool_error { p { role: "alert", class: "ui-error", "{error}" } }
                    if data.github.pool_loaded {
                        p { if data.github.pool_active { "Selected subset active" } else { "All installed repositories active" } }
                        for repo in data.github.repositories.iter().cloned() {
                            label { class: "provider-discovered", input { r#type: "checkbox", checked: repo.selected, disabled: data.github.pool_status.pending,
                                onchange: move |event| on_intent.call(ConnectionIntent::ToggleRepository(repo.id, event.checked())) }
                                "{repo.label}"
                            }
                        }
                        div { class: "ui-actions",
                            ActionButton { label: "Apply repository pool", busy: data.github.pool_status.pending, disabled: !data.github.pool_status.dirty || !data.github.repositories.iter().any(|repo| repo.selected),
                                onclick: move |_| on_intent.call(ConnectionIntent::SavePool) }
                            ActionButton { label: "Use all installed repositories…", disabled: data.github.pool_status.pending,
                                onclick: move |_| on_intent.call(ConnectionIntent::AllRepositories) }
                            ActionButton { label: "Discard pool changes", disabled: data.github.pool_status.pending || !data.github.pool_status.dirty,
                                onclick: move |_| on_intent.call(ConnectionIntent::Discard("github:pool".into())) }
                        }
                    }
                    FormFeedback { status: data.github.pool_status.clone() }
                }
                section { class: "provider-card", id: "settings-private-hosts", h3 { "Private-host access" }
                    p { class: "settings-help", "Grants are per agent, host and pinned address. Revoking removes all addresses for this host on that agent, affecting subsequent requests; other agents are unchanged." }
                    if data.hosts.is_empty() { p { "No active grants." } }
                    for grant in data.hosts {
                        div { class: "connection-grant", key: "{grant.target}", h4 { "{grant.host}" }
                            p { "{grant.agent_label} · {grant.agent_id}" }
                            p { "Approved addresses: " {grant.addresses.join(", ")} }
                            p { "Granted: {grant.granted}" }
                            ActionButton { label: "Revoke agent's host access…", tone: ButtonTone::Danger, busy: grant.status.pending,
                                onclick: { let agent = grant.agent_id.clone(); let host = grant.host.clone(); move |_| on_intent.call(ConnectionIntent::RevokeHost(agent.clone(), host.clone())) } }
                            FormFeedback { status: grant.status.clone() }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
