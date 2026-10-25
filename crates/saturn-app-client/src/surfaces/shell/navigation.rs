use super::*;
use dioxus::prelude::*;

#[component]
pub fn AgentAvatar(agent: AgentRow) -> Element {
    let class = format!("ui-shell-avatar ui-shell-avatar-{}", agent.status.class());
    let mut failed_src = use_signal(|| None::<String>);
    let source = agent
        .avatar_src
        .filter(|src| failed_src.read().as_ref() != Some(src));
    rsx! { span { class, aria_hidden: "true",
        AvatarOrbit { front: false }
        if let Some(src) = source {
            img { class:"ui-shell-avatar-image", src:src.clone(), alt:"", onerror:move |_| failed_src.set(Some(src.clone())) }
        } else { span { class: "ui-shell-avatar-glyph", "{agent.initial}" } }
        AvatarOrbit { front: true }
    } }
}
/// Exact v39 two-sided orbital SVG, not a replacement diamond or a flat ellipse.
#[component]
fn AvatarOrbit(front: bool) -> Element {
    let class = if front {
        "ui-shell-exec-orbit ui-shell-orbit-front"
    } else {
        "ui-shell-exec-orbit ui-shell-orbit-back"
    };
    let arc = if front {
        "M5 30 A31 9 0 0 0 67 30"
    } else {
        "M5 30 A31 9 0 0 1 67 30"
    };
    let outer = if front {
        "M3 30 A33 10.5 0 0 0 69 30"
    } else {
        "M3 30 A33 10.5 0 0 1 69 30"
    };
    rsx! { svg { class, view_box: "0 0 72 60", "aria-hidden": "true",
        g { transform: "rotate(-23 36 30)",
            path { class: "ui-shell-orbit-ring", d: arc }
            path { class: "ui-shell-orbit-ring", opacity: "0.48", d: outer }
            circle { class: if front { "ui-shell-orbit-moon ui-shell-moon-near" } else { "ui-shell-orbit-moon ui-shell-moon-rear" }, cx: "36", cy: "30", r: "1.45" }
        }
    } }
}

#[component]
pub fn AgentStatusView(status: AgentStatus, #[props(default)] stale: bool) -> Element {
    let label = if stale {
        format!("{} · stale", status.label())
    } else {
        status.label().into()
    };
    rsx! { span { class: "ui-shell-status ui-shell-status-{status.class()}", "data-stale": stale.to_string(),
        span { class: "ui-shell-status-dot", aria_hidden: "true" }
        "{label}"
    } }
}

#[component]
pub fn ShellNavigation(
    id: String,
    navigation: NavigationModel,
    sidebar: SidebarState,
    #[props(default = true)] preserve_input_focus: bool,
    #[props(default = "Ctrl+E".to_owned())] launcher_hint: String,
    #[props(default = true)] show_hotkey_hints: bool,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let needs_id = format!("{id}-needs");
    let tree_id = format!("{id}-agents");
    let favorites_id = format!("{id}-favorites");
    let total = needs_you_total(&navigation.needs_you);
    let branches = branch_rows(&navigation.agents);
    let favorite_count = navigation
        .agents
        .iter()
        .filter(|agent| agent.favorite)
        .count();
    rsx! {
        nav { class: "ui-shell-sidebar", aria_label: "Main navigation",
            div { class: "ui-shell-sidebar-head",
                button { class: "ui-shell-collapse", aria_label: if sidebar.collapsed { "Expand sidebar" } else { "Collapse sidebar" },
                    aria_expanded: (!sidebar.collapsed).to_string(),
                    onmousedown: move |event| { if preserve_input_focus { event.prevent_default(); } },
                    onclick: move |_| on_intent.call(ShellIntent::ToggleSidebar), "◧"
                }
                button { class: "ui-shell-brand ui-shell-label", tabindex: if sidebar.collapsed { "-1" } else { "0" },
                    aria_label: "Saturn · New chat", onclick: move |_| on_intent.call(ShellIntent::NewChat),
                    span { "Saturn" }
                }
            }
            div { class: "ui-shell-sidebar-scroll",
                button { class: "ui-shell-nav-row ui-shell-new", title: "New chat", aria_label: "New chat",
                    onclick: move |_| on_intent.call(ShellIntent::NewChat),
                    span { class: "ui-shell-nav-icon", aria_hidden: "true", "+" }
                    span { class: "ui-shell-label", "New chat" }
                    if show_hotkey_hints { kbd { class: "ui-shell-label", "G" } }
                }
                button { class: "ui-shell-nav-row", title: "Find agent", aria_label: "Find agent",
                    onclick: move |_| on_intent.call(ShellIntent::ToggleLauncher),
                    span { class: "ui-shell-nav-icon", aria_hidden: "true", "⌕" }
                    span { class: "ui-shell-label", "Find agent" }
                    if show_hotkey_hints { kbd { class: "ui-shell-label", "{launcher_hint}" } }
                }
                button { class:"ui-shell-nav-row", title:"Files", aria_label:"Files", onclick:move |_| on_intent.call(ShellIntent::Files),
                    span { class:"ui-shell-nav-icon", aria_hidden:"true", "▤" }
                    span { class:"ui-shell-label", "Files" }
                }
                if navigation.can_manage_agents {
                    button { class:"ui-shell-nav-row", title:"Manage agents", aria_label:"Manage agents", onclick:move |_| on_intent.call(ShellIntent::ManageAgents),
                        span { class:"ui-shell-nav-icon", aria_hidden:"true", "☷" }
                        span { class:"ui-shell-label", "Manage agents" }
                    }
                }
                section { class: "ui-shell-needs", aria_label: "Needs you",
                    button { class: "ui-shell-section-toggle", aria_expanded: navigation.needs_open.to_string(), aria_controls: needs_id.clone(),
                        aria_label: format!("Needs you · {total} requests"),
                        onclick: move |_| on_intent.call(ShellIntent::ToggleNeeds),
                        span { class: "ui-shell-disclosure", aria_hidden: "true", if navigation.needs_open { "⌄" } else { "›" } }
                        span { class: "ui-shell-label", "Needs you" }
                        if !navigation.needs_open && total > 0 {
                            span { class: "ui-shell-count", "{total}" }
                        }
                    }
                    div { id: needs_id, class: "ui-shell-needs-list", hidden: !navigation.needs_open,
                        for request in navigation.needs_you.iter().filter(|request| request.pending_requests > 0) {
                            button { key: "{request.agent_id}", class: "ui-shell-request-row", title: "{request.agent_name} · {request.pending_requests} requests",
                                onclick: { let agent_id = request.agent_id.clone(); let request_id = request.oldest_request_id.clone(); move |_| on_intent.call(ShellIntent::OpenRequest { agent_id: agent_id.clone(), request_id: request_id.clone() }) },
                                span { class: "ui-shell-avatar", aria_hidden: "true", span { class: "ui-shell-avatar-glyph", "{request.agent_name.chars().next().unwrap_or('?')}" } }
                                span { class: "ui-shell-label ui-shell-request-text",
                                    strong { "{request.agent_name}" }
                                    span { "{request.safe_preview}" }
                                }
                                span { class: "ui-shell-count", "{request.pending_requests}" }
                            }
                        }
                    }
                }
                if favorite_count > 0 {
                    section { class: "ui-shell-favorites", aria_label: "Personal favorites",
                        button { class: "ui-shell-favorites-heading ui-shell-label", r#type: "button",
                            aria_label: format!("Favorites · {}", descendant_label(favorite_count)),
                            aria_expanded: navigation.favorites_open.to_string(), aria_controls: favorites_id.clone(),
                            tabindex: if sidebar.collapsed { "-1" } else { "0" },
                            onclick: move |_| on_intent.call(ShellIntent::ToggleFavorites),
                            span { class: "ui-shell-favorites-disclosure", aria_hidden: "true", if navigation.favorites_open { "⌄" } else { "›" } }
                            span { "Favorites" }
                            span { class: "ui-shell-favorites-count", "{favorite_count}" }
                        }
                        div { id: favorites_id, class: "ui-shell-favorites-list", hidden: !navigation.favorites_open,
                            for agent in navigation.agents.iter().filter(|agent| agent.favorite) {
                                FavoriteNavRow { key: "fav-{agent.id}", agent: agent.clone(), selected: navigation.selected_agent.as_ref() == Some(&agent.id), on_intent }
                            }
                        }
                    }
                }
                section { class: "ui-shell-swarm", aria_label: "Agents",
                    button { class: "ui-shell-section-toggle", aria_expanded: navigation.swarm_open.to_string(), aria_controls: tree_id.clone(),
                        aria_label: "Agents", onclick: move |_| on_intent.call(ShellIntent::ToggleSwarm),
                        span { class: "ui-shell-disclosure", aria_hidden: "true", if navigation.swarm_open { "⌄" } else { "›" } }
                        span { class: "ui-shell-label", "Agents" }
                    }
                    div { id: tree_id, class: "ui-shell-tree", hidden: !navigation.swarm_open,
                        for branch in branches {
                            AgentTreeBranch { key: "{branch.agent.id}", prefix: id.clone(), branch, selected_id: navigation.selected_agent.clone(), rail: sidebar.collapsed, on_intent }
                        }
                    }
                }
            }
            div { class: "ui-shell-user ui-shell-nav-row",
                span { class: "ui-shell-user-avatar", aria_hidden: "true", "{navigation.user_name.chars().next().unwrap_or('?')}" }
                span { class: "ui-shell-label", "{navigation.user_name}" }
                button { class: "ui-shell-user-gear", r#type: "button", aria_label: "Open Settings", title: "Settings", onclick: move |_| on_intent.call(ShellIntent::Settings), "⚙" }
            }
        }
    }
}
#[derive(Clone, PartialEq)]
struct NavBranch {
    agent: AgentRow,
    children: Vec<NavBranch>,
    descendants: usize,
}
/// Input is the existing depth-ordered display model, not a fetched agent tree.
fn branch_rows(rows: &[AgentRow]) -> Vec<NavBranch> {
    let mut branches = Vec::new();
    let mut index = 0;
    while index < rows.len() {
        let agent = rows[index].clone();
        let end = (index + 1..rows.len())
            .find(|&next| rows[next].depth <= agent.depth)
            .unwrap_or(rows.len());
        branches.push(NavBranch {
            agent,
            children: branch_rows(&rows[index + 1..end]),
            descendants: end - index - 1,
        });
        index = end;
    }
    branches
}

#[component]
fn AgentTreeBranch(
    prefix: String,
    branch: NavBranch,
    selected_id: Option<String>,
    rail: bool,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    // Disclosure is local presentation only; it neither changes the controlled
    // selection nor invents a creation, permission, or runtime action.
    let mut open = use_signal(|| true);
    let parent = !branch.children.is_empty();
    let children_id = format!("{prefix}-branch-{}", branch.agent.id);
    let count_label = descendant_label(branch.descendants);
    rsx! {
        div { class: if parent { "ui-shell-tree-node ui-shell-tree-parent" } else { "ui-shell-tree-node" }, "data-agent-id": branch.agent.id.clone(), "data-scroll": (branch.agent.depth == 0 && branch.descendants > 3).to_string(),
            div { class: "ui-shell-tree-line",
                AgentNavRow { agent: branch.agent.clone(), selected: selected_id.as_ref() == Some(&branch.agent.id), on_intent }
                if parent {
                    button { class: "ui-shell-branch-toggle ui-shell-label", r#type: "button",
                        aria_label: format!("{} descendants · {count_label}", branch.agent.name),
                        aria_expanded: open().to_string(), aria_controls: children_id.clone(), tabindex: if rail { "-1" } else { "0" },
                        onclick: move |_| { let next = !open(); open.set(next); },
                        span { class: "ui-shell-branch-chevron", aria_hidden: "true", if open() { "⌄" } else { "›" } } "{count_label}"
                    }
                }
            }
            if parent {
                div { id: children_id, class: "ui-shell-branch-body", "data-open": open().to_string(), inert: (!open()).then_some(""),
                    div { class: "ui-shell-branch-inner",
                        div { class: "ui-shell-tree-children",
                            for child in branch.children {
                                AgentTreeBranch { key: "{child.agent.id}", prefix: prefix.clone(), branch: child, selected_id: selected_id.clone(), rail, on_intent }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn descendant_label(count: usize) -> String {
    format!("{count} {}", if count == 1 { "agent" } else { "agents" })
}

#[component]
fn FavoriteNavRow(
    agent: AgentRow,
    selected: bool,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let class = if selected {
        "ui-shell-favorite-row ui-shell-selected"
    } else {
        "ui-shell-favorite-row"
    };
    let agent_id = agent.id.clone();
    let label = format!(
        "{} · {}{}",
        agent.name,
        agent.status.label(),
        if agent.stale { " · stale" } else { "" }
    );
    rsx! {
        button { class, r#type: "button", "data-agent-id": agent.id.clone(), title: label.clone(), aria_label: label, aria_current: if selected { "page" } else { "false" },
            onclick: move |_| on_intent.call(ShellIntent::SelectAgent(agent_id.clone())),
            AgentAvatar { agent: agent.clone() }
            span { class: "ui-shell-label ui-shell-favorite-copy",
                span { class: "ui-shell-favorite-line",
                    strong { "{agent.name}" }
                    span { class: "ui-shell-favorite-star", aria_hidden: "true", "★" }
                }
                span { class: "ui-shell-favorite-role", "{agent.role}" }
            }
        }
    }
}

#[component]
fn AgentNavRow(agent: AgentRow, selected: bool, on_intent: EventHandler<ShellIntent>) -> Element {
    let depth = agent.depth.min(2);
    let class = format!(
        "ui-shell-agent-row ui-shell-depth-{depth}{}",
        if selected { " ui-shell-selected" } else { "" }
    );
    let agent_id = agent.id.clone();
    let label = format!(
        "{} · {}{}",
        agent.name,
        agent.status.label(),
        if agent.stale { " · stale" } else { "" }
    );
    rsx! {
        button { class, r#type: "button", "data-agent-id": agent.id.clone(), title: label.clone(), aria_label: label, aria_current: if selected { "page" } else { "false" },
            onclick: move |_| on_intent.call(ShellIntent::SelectAgent(agent_id.clone())),
            AgentAvatar { agent: agent.clone() }
            span { class: "ui-shell-label ui-shell-agent-text", strong { "{agent.name}" } span { "{agent.role}" } }
            span { class: "ui-shell-row-status ui-shell-status-{agent.status.class()}", "data-stale": agent.stale.to_string(), aria_hidden: "true" }
        }
    }
}

#[component]
pub fn ShellHeader(
    id: String,
    model: HeaderModel,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let agent_id = model.agent.id.clone();
    let act = EventHandler::new(move |action| {
        on_intent.call(ShellIntent::AgentAction {
            agent_id: agent_id.clone(),
            action,
        })
    });
    let capabilities = model.capabilities;
    rsx! {
        header { class: "ui-shell-header",
            div { class: "ui-shell-header-identity",
                AgentAvatar { agent: model.agent.clone() }
                div { strong { "{model.agent.name}" } AgentStatusView { status: model.agent.status, stale: model.agent.stale } }
            }
            div { class: "ui-shell-header-actions",
                if capabilities.ask { HeaderAction { label: "Ask", disabled: model.busy, onclick: move |_| act.call(AgentAction::Ask) } }
                if capabilities.stop { HeaderAction { label: "Stop", disabled: model.busy, onclick: move |_| act.call(AgentAction::Stop) } }
                if capabilities.resume { HeaderAction { label: "Resume", disabled: model.busy, onclick: move |_| act.call(AgentAction::Resume) } }
                if capabilities.retry && model.agent.status == AgentStatus::Error { HeaderAction { label: "Retry", disabled: model.busy, onclick: move |_| act.call(AgentAction::Retry) } }
                if capabilities.loadout { HeaderAction { label: "Loadout", onclick: move |_| act.call(AgentAction::Loadout) } }
                if capabilities.duplicate || capabilities.delete || capabilities.favorite || capabilities.avatar {
                    button { class: "ui-shell-header-button", aria_label: "Agent actions", aria_expanded: model.menu_open.to_string(), aria_controls: format!("{id}-menu"),
                        onclick: move |_| on_intent.call(ShellIntent::ToggleAgentMenu), "•••" }
                }
            }
            if let Some(error) = model.error { p { class: "ui-shell-action-error", role: "status", "{error}" } }
            if model.menu_open {
                div { id: format!("{id}-menu"), class: "ui-shell-agent-menu", role: "group", aria_label: "Agent actions",
                    if capabilities.favorite { HeaderAction { label: if model.agent.favorite { "Remove favorite" } else { "Favorite" }, disabled: model.busy, onclick: move |_| act.call(AgentAction::ToggleFavorite) } }
                    if capabilities.duplicate { HeaderAction { label: "Duplicate", disabled: model.busy, onclick: move |_| act.call(AgentAction::Duplicate) } }
                    if capabilities.avatar { HeaderAction { label:"Edit avatar", disabled:model.busy, onclick:move |_| act.call(AgentAction::Avatar) } }
                    if capabilities.delete { HeaderAction { label: "Terminate", disabled: model.busy, onclick: move |_| act.call(AgentAction::Delete) } }
                }
            }
        }
    }
}
#[component]
fn HeaderAction(
    label: String,
    #[props(default)] disabled: bool,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! { button { class: "ui-shell-header-button", r#type: "button", disabled, onclick, "{label}" } }
}

#[cfg(all(test, feature = "ui-gallery"))]
mod tests {
    use super::*;
    #[test]
    fn depth_order_builds_real_branches_and_truthful_descendant_counts() {
        let model = super::super::preview::fixture_navigation(true);
        let branches = branch_rows(&model.agents);
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0].agent.id, "atlas");
        assert_eq!(branches[0].descendants, 2);
        assert_eq!(branches[0].children[0].agent.id, "sable");
        assert_eq!(branches[0].children[0].descendants, 1);
        assert_eq!(branches[0].children[0].children[0].agent.id, "iris");
        assert_eq!(branches[1].agent.id, "forge");
        assert!(branches[1].children.is_empty());
    }
    fn render(root: fn() -> Element) -> String {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn parent_selection_and_disclosure_are_distinct_native_controls() {
        let html = render(|| {
            let model = super::super::preview::fixture_navigation(true);
            rsx! { AgentTreeBranch {
                prefix: "tree", branch: branch_rows(&model.agents).remove(0),
                selected_id: Some("atlas".into()), rail: false, on_intent: |_| {},
            } }
        });
        let line = html
            .split("ui-shell-tree-line")
            .nth(1)
            .unwrap()
            .split("</div>")
            .next()
            .unwrap();
        assert_eq!(line.matches("<button").count(), 2);
        assert_eq!(line.matches("</button>").count(), 2);
        assert!(line.contains("data-agent-id=\"atlas\""));
        assert!(line.contains("aria-current=\"page\""));
        assert!(line.contains("aria-expanded=\"true\""));
        assert!(line.contains("aria-controls=\"tree-branch-atlas\""));
        assert_eq!(line.matches("type=\"button\"").count(), 2);
    }

    #[test]
    fn only_long_root_descendants_create_a_nested_scroll_boundary() {
        let html = render(|| {
            let mut model = super::super::preview::fixture_navigation(true);
            let mut rows = vec![model.agents.remove(0)];
            for index in 0..8 {
                let mut child = rows[0].clone();
                child.id = format!("child-{index}");
                child.depth = 1;
                rows.push(child);
            }
            rsx! { AgentTreeBranch {
                prefix: "tree", branch: branch_rows(&rows).remove(0),
                selected_id: None, rail: false, on_intent: |_| {},
            } }
        });
        assert_eq!(html.matches("data-scroll=\"true\"").count(), 1);
        assert_eq!(html.matches("data-scroll=\"false\"").count(), 8);
        assert_eq!(html.matches("ui-shell-branch-inner").count(), 1);
    }

    #[test]
    fn idle_and_error_states_keep_both_orbit_nodes_for_visual_exit_only() {
        let html = render(|| {
            let agent = super::super::preview::fixture_navigation(true)
                .agents
                .remove(0);
            rsx! {
                for status in [AgentStatus::Working, AgentStatus::Idle, AgentStatus::Reconnecting, AgentStatus::Error, AgentStatus::Paused] {
                    div { "data-case": status.class(),
                        AgentAvatar { agent: AgentRow { status, ..agent.clone() } }
                        AgentStatusView { status }
                    }
                }
            }
        });
        for status in [
            AgentStatus::Working,
            AgentStatus::Idle,
            AgentStatus::Reconnecting,
            AgentStatus::Error,
            AgentStatus::Paused,
        ] {
            let marker = format!("data-case=\"{}\"", status.class());
            let section = html
                .split(&marker)
                .nth(1)
                .unwrap()
                .split("</div>")
                .next()
                .unwrap();
            assert_eq!(section.matches("viewBox=\"0 0 72 60\"").count(), 2);
            assert!(section.contains(&format!("ui-shell-avatar-{}", status.class())));
            assert!(section.contains(status.label()));
        }
    }
}
