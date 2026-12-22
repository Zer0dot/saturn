use super::*;
use dioxus::prelude::*;

#[component]
pub fn AgentAvatar(agent: AgentRow) -> Element {
    let class = format!("ui-shell-avatar ui-shell-avatar-{}", agent.status.class());
    let working = agent.status == AgentStatus::Working;
    let mounted = use_orbit(working);
    let mut failed_src = use_signal(|| None::<String>);
    let source = agent
        .avatar_src
        .filter(|src| failed_src.read().as_ref() != Some(src));
    rsx! { span { class, aria_hidden: "true",
        if mounted { crate::surfaces::cassini::CassiniOrbit { front: Some(false), active: working } }
        if let Some(src) = source {
            img { class:"ui-shell-avatar-image", src:src.clone(), alt:"", onerror:move |_| failed_src.set(Some(src.clone())) }
        } else { span { class: "ui-shell-avatar-glyph", "{agent.initial}" } }
        if mounted { crate::surfaces::cassini::CassiniOrbit { front: Some(true), active: working } }
    } }
}
// Keep the rings only through their exit fade. Reactivation cancels the pending drop.
fn use_orbit(working: bool) -> bool {
    let mut mounted = use_signal(|| working);
    let _exit = use_resource(use_reactive((&working,), move |(working,)| async move {
        if working {
            mounted.set(true);
        } else if *mounted.peek() {
            crate::dom::sleep(300).await;
            mounted.set(false);
        }
    }));
    working || mounted()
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
    /// Beside the wordmark: the host's canvas switcher, if it has one.
    #[props(default)]
    canvases: Option<Element>,
) -> Element {
    let needs_id = format!("{id}-needs");
    let tree_id = format!("{id}-agents");
    let favorites_id = format!("{id}-favorites");
    let errors = navigation.needs_you_errors();
    let requests = needs_you_total(&navigation.needs_you);
    let total = requests + errors.len();
    let needs_label = match errors.len() {
        0 => format!("Needs you · {requests} requests"),
        1 => format!("Needs you · {requests} requests · 1 error"),
        n => format!("Needs you · {requests} requests · {n} errors"),
    };
    let recent_rows: Vec<AgentRow> = navigation.recent_rows().into_iter().cloned().collect();
    let recent_id = format!("{id}-recent");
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
                if let Some(canvases) = canvases { {canvases} }
            }
            scroll_edges::ScrollBoundary { id: format!("{id}-scroll"), class: "ui-shell-sidebar-scroll-frame", viewport_class: "ui-shell-sidebar-scroll",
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
                section { class: "ui-shell-needs", aria_label: "Needs you",
                    button { class: "ui-shell-section-toggle", aria_expanded: navigation.needs_open.to_string(), aria_controls: needs_id.clone(),
                        aria_label: needs_label,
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
                                if let Some(agent) = navigation.agents.iter().find(|agent| agent.id == request.agent_id) {
                                    AgentAvatar { agent: agent.clone() }
                                } else {
                                    span { class: "ui-shell-avatar", aria_hidden: "true", span { class: "ui-shell-avatar-glyph", "{request.agent_name.chars().next().unwrap_or('?')}" } }
                                }
                                span { class: "ui-shell-label ui-shell-request-text",
                                    names::AgentName { id: format!("{id}-request-name-{}", request.agent_id), name: request.agent_name.clone() }
                                    names::AgentName { id: format!("{id}-request-detail-{}", request.agent_id), name: request.safe_preview.clone(), detail: true }
                                }
                                span { class: "ui-shell-count", "{request.pending_requests}" }
                            }
                        }
                        for agent in errors {
                            button { key: "{agent.id}", class: "ui-shell-request-row", title: "{agent.name} · Error",
                                aria_label: "{agent.name} · Error",
                                onclick: { let id = agent.id.clone(); move |_| on_intent.call(ShellIntent::SelectAgent(id.clone())) },
                                AgentAvatar { agent: agent.clone() }
                                span { class: "ui-shell-label ui-shell-request-text",
                                    names::AgentName { id: format!("{id}-error-name-{}", agent.id), name: agent.name.clone() }
                                    span { "Error" }
                                }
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
                        scroll_edges::ScrollBoundary { id: favorites_id.clone(), class: "ui-shell-favorites-scroll-frame", viewport_class: "ui-shell-favorites-list", hidden: !navigation.favorites_open,
                            for agent in navigation.agents.iter().filter(|agent| agent.favorite) {
                                AgentNavRow { key: "fav-{agent.id}", prefix: id.clone(), favorite: true, agent: agent.clone(), selected: navigation.selected_agent.as_ref() == Some(&agent.id), on_intent }
                            }
                        }
                    }
                }
                if !recent_rows.is_empty() {
                    section { class: "ui-shell-recent", aria_label: "Recent",
                        button { class: "ui-shell-section-toggle", aria_expanded: navigation.recent_open.to_string(), aria_controls: recent_id.clone(),
                            aria_label: "Recent", onclick: move |_| on_intent.call(ShellIntent::ToggleRecent),
                            span { class: "ui-shell-disclosure", aria_hidden: "true", if navigation.recent_open { "⌄" } else { "›" } }
                            span { class: "ui-shell-label", "Recent" }
                        }
                        div { id: recent_id, class: "ui-shell-recent-list", hidden: !navigation.recent_open,
                            for agent in recent_rows {
                                AgentNavRow { key: "recent-{agent.id}", prefix: id.clone(), section: "recent", selected: navigation.selected_agent.as_ref() == Some(&agent.id), agent: AgentRow { depth: 0, ..agent }, on_intent }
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
                AgentNavRow { prefix: prefix.clone(), agent: branch.agent.clone(), selected: selected_id.as_ref() == Some(&branch.agent.id), on_intent }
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
                scroll_edges::ScrollBoundary { id: children_id.clone(), class: "ui-shell-branch-body", viewport_class: "ui-shell-branch-inner", open: open(),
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

fn descendant_label(count: usize) -> String {
    format!("{count} {}", if count == 1 { "agent" } else { "agents" })
}

#[component]
fn AgentNavRow(
    prefix: String,
    agent: AgentRow,
    selected: bool,
    /// Id namespace so the same agent can appear in several sections.
    #[props(default = "tree")]
    section: &'static str,
    /// Favorites layout: name over role, a star, and no status dot.
    #[props(default)]
    favorite: bool,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let mut class = if favorite {
        "ui-shell-favorite-row".to_owned()
    } else {
        format!("ui-shell-agent-row ui-shell-depth-{}", agent.depth.min(2))
    };
    if selected {
        class.push_str(" ui-shell-selected");
    }
    let agent_id = agent.id.clone();
    let context_id = agent.id.clone();
    let keyboard_id = agent.id.clone();
    let label = format!(
        "{} · {}{}",
        agent.name,
        agent.status.label(),
        if agent.stale { " · stale" } else { "" }
    );
    rsx! {
        button { class, r#type: "button", "data-agent-id": agent.id.clone(), title: label.clone(), aria_label: label, aria_haspopup: "menu", aria_current: if selected { "page" } else { "false" },
            onclick: move |_| on_intent.call(ShellIntent::SelectAgent(agent_id.clone())),
            oncontextmenu: move |event: MouseEvent| {
                event.prevent_default(); event.stop_propagation();
                let point = event.client_coordinates();
                on_intent.call(ShellIntent::OpenAgentMenu { agent_id: context_id.clone(), x: point.x, y: point.y });
            },
            onkeydown: move |event: KeyboardEvent| {
                if context_key(&event.key(), event.modifiers().shift()) {
                    event.prevent_default(); event.stop_propagation();
                    let (x,y) = platform::active_menu_point();
                    on_intent.call(ShellIntent::OpenAgentMenu { agent_id: keyboard_id.clone(), x, y });
                }
            },
            AgentAvatar { agent: agent.clone() }
            if favorite {
                span { class: "ui-shell-label ui-shell-favorite-copy",
                    span { class: "ui-shell-favorite-line",
                        names::AgentName { id: format!("{prefix}-favorite-name-{}", agent.id), name: agent.name.clone() }
                        span { class: "ui-shell-favorite-star", aria_hidden: "true", "★" }
                    }
                    names::AgentName { id: format!("{prefix}-favorite-role-{}", agent.id), name: agent.role.clone(), detail: true, class: "ui-shell-favorite-role" }
                }
            } else {
                span { class: "ui-shell-label ui-shell-agent-text",
                    names::AgentName { id: format!("{prefix}-{section}-name-{}", agent.id), name: agent.name.clone() }
                }
                span { class: "ui-shell-row-status ui-shell-status-{agent.status.class()}", "data-stale": agent.stale.to_string(), aria_hidden: "true" }
            }
        }
    }
}

fn context_key(key: &Key, shift: bool) -> bool {
    *key == Key::ContextMenu || shift && *key == Key::F10
}

/// Context target is independent of the currently open conversation. Only an
/// activated item dispatches the existing guarded target-aware root intent.
#[component]
pub(super) fn AgentContextMenu(
    id: String,
    model: AgentMenuModel,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let header = model.header;
    let capabilities = header.capabilities;
    let agent_id = header.agent.id.clone();
    let conversation_id = agent_id.clone();
    let label = format!("{} actions", header.agent.name);
    let act = use_callback(move |action| {
        on_intent.call(ShellIntent::CloseAgentMenu);
        on_intent.call(ShellIntent::AgentAction {
            agent_id: agent_id.clone(),
            action,
        });
    });
    platform::use_menu_focus(id.clone());
    let mount_id = id.clone();
    let key_id = id.clone();
    let mut point = use_signal(|| (model.x, model.y));
    platform::use_menu_reflow(id.clone(), model.x, model.y, point);
    let (x, y) = point();
    rsx! {
        div { class: "ui-shell-menu-dismiss", "aria-hidden": "true",
            onpointerdown: move |_| on_intent.call(ShellIntent::CloseAgentMenu),
            oncontextmenu: move |event| { event.prevent_default(); on_intent.call(ShellIntent::CloseAgentMenu); },
        }
        div { id, class: "ui-shell-agent-menu", role: "menu", aria_label: label, style: "left:{x}px;top:{y}px;",
            onmounted: move |_| {
                if let Some(next) = platform::place_menu(&mount_id, model.x, model.y) { point.set(next); }
                platform::move_menu_focus(&mount_id, Key::Home);
            },
            onkeydown: move |event: KeyboardEvent| {
                match event.key() {
                    Key::ArrowDown | Key::ArrowUp | Key::Home | Key::End => {
                        event.prevent_default(); event.stop_propagation();
                        platform::move_menu_focus(&key_id, event.key());
                    }
                    Key::Escape => { event.prevent_default(); event.stop_propagation(); on_intent.call(ShellIntent::CloseAgentMenu); }
                    Key::Tab => { on_intent.call(ShellIntent::CloseAgentMenu); }
                    _ => {}
                }
            },
            div { class: "ui-shell-menu-agent", "{header.agent.name}" }
            MenuAction { label: "Open conversation", icon: "↗", onclick: move |_| {
                on_intent.call(ShellIntent::CloseAgentMenu);
                on_intent.call(ShellIntent::SelectAgent(conversation_id.clone()));
            } }
            if capabilities.favorite { MenuAction { label: if header.agent.favorite { "Remove favorite" } else { "Favorite" }, icon: if header.agent.favorite { "★" } else { "☆" }, disabled: header.busy, onclick: move |_| act.call(AgentAction::ToggleFavorite) } }
            if capabilities.loadout { MenuAction { label: "Loadout", icon: "ⓘ", disabled: header.busy, onclick: move |_| act.call(AgentAction::Loadout) } }
            if capabilities.ask || capabilities.duplicate || capabilities.avatar { div { class: "ui-shell-menu-separator", role: "separator" } }
            if capabilities.ask { MenuAction { label: "Ask agent", icon: "?", disabled: header.busy, onclick: move |_| act.call(AgentAction::Ask) } }
            if capabilities.stop || capabilities.retry || capabilities.delete { div { class: "ui-shell-menu-separator", role: "separator" } }
            if capabilities.stop { MenuAction { label: "Stop", icon: "■", danger: true, disabled: header.busy, onclick: move |_| act.call(AgentAction::Stop) } }
            if capabilities.retry && header.agent.status == AgentStatus::Error { MenuAction { label: "Retry", icon: "↻", disabled: header.busy, onclick: move |_| act.call(AgentAction::Retry) } }
            if capabilities.duplicate { MenuAction { label: "Duplicate", icon: "⑂", disabled: header.busy, onclick: move |_| act.call(AgentAction::Duplicate) } }
            if capabilities.avatar { MenuAction { label: "Edit avatar", icon: "◉", disabled: header.busy, onclick: move |_| act.call(AgentAction::Avatar) } }
            if capabilities.delete {
                super::DelayedConfirmButton { identity: format!("terminate:{}", header.agent.id), label: "Terminate", menu: true, disabled: header.busy,
                    description: "Stop work, clear queued callbacks and remove the workspace. History is retained.",
                    on_confirm: move |_| act.call(AgentAction::Delete) }
            }
            if let Some(error) = header.error { p { class: "ui-shell-menu-error", role: "status", "{error}" } }
        }
    }
}
#[component]
fn MenuAction(
    label: String,
    icon: String,
    #[props(default)] disabled: bool,
    #[props(default)] danger: bool,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! { button { class: "ui-shell-menu-action", "data-danger": danger.to_string(), role: "menuitem", r#type: "button", disabled, onclick,
        span { class: "ui-shell-menu-icon", "aria-hidden": "true", "{icon}" } span { "{label}" }
    } }
}

#[component]
pub fn ShellHeader(
    id: String,
    model: HeaderModel,
    #[props(default)] drawer_active: bool,
    #[props(default)] drawer_open: bool,
    #[props(default)] drawer_id: Option<String>,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let agent_id = model.agent.id.clone();
    let act = use_callback(move |action| {
        on_intent.call(ShellIntent::AgentAction {
            agent_id: agent_id.clone(),
            action,
        })
    });
    let capabilities = model.capabilities;
    rsx! {
        header { class: "ui-shell-header",
            div { class: "ui-shell-header-identity",
                div { class: "ui-shell-header-avatar", role: "group", aria_label: format!("{} avatar", model.agent.name), title: model.agent.name.clone(),
                    AgentAvatar { agent: model.agent.clone() }
                    if capabilities.avatar {
                        button { class: "ui-shell-header-avatar-edit", r#type: "button", aria_label: "Edit avatar", title: "Edit avatar", disabled: model.busy,
                            onclick: move |_| act.call(AgentAction::Avatar),
                            svg { view_box: "0 0 24 24", fill: "currentColor", "aria-hidden": "true",
                                path { d: "M3 17.25V21h3.75L17.81 9.94l-3.75-3.75L3 17.25ZM20.71 7.04a1 1 0 0 0 0-1.42l-2.34-2.34a1 1 0 0 0-1.42 0l-1.83 1.83 3.75 3.75 1.84-1.82Z" }
                            }
                        }
                    }
                }
                h2 { class: "ui-shell-header-name", title: model.agent.name.clone(), "{model.agent.name}" }
            }
            div { class: "ui-shell-header-actions",
                if capabilities.stop { HeaderAction { label: "Stop", disabled: model.busy, onclick: move |_| act.call(AgentAction::Stop) } }
                if capabilities.retry && model.agent.status == AgentStatus::Error { HeaderAction { label: "Retry", disabled: model.busy, onclick: move |_| act.call(AgentAction::Retry) } }
                if capabilities.loadout {
                    button { id: format!("{id}-info"), class: "ui-shell-info", r#type: "button",
                        aria_label: "Open Loadout", title: "Agent context", inert: drawer_active.then_some("true"),
                        aria_controls: drawer_id, aria_expanded: drawer_open.to_string(),
                        aria_hidden: drawer_active.to_string(), tabindex: if drawer_active { "-1" } else { "0" },
                        onclick: move |_| act.call(AgentAction::Loadout), "ⓘ" }
                }
            }
            if let Some(error) = model.error { p { class: "ui-shell-action-error", role: "status", "{error}" } }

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

#[cfg(test)]
mod tests {
    use super::*;

    fn agents() -> Vec<AgentRow> {
        [
            ("atlas", "Atlas", "Research", 0, AgentStatus::Working, true),
            ("sable", "Sable", "Sources", 1, AgentStatus::Idle, false),
            (
                "iris",
                "Iris",
                "Evidence",
                2,
                AgentStatus::Reconnecting,
                false,
            ),
            ("forge", "Forge", "Build", 0, AgentStatus::Error, false),
        ]
        .into_iter()
        .map(|(id, name, role, depth, status, favorite)| AgentRow {
            id: id.into(),
            name: name.into(),
            role: role.into(),
            initial: name[..1].into(),
            depth,
            status,
            favorite,
            ..Default::default()
        })
        .collect()
    }

    #[test]
    fn only_native_context_key_or_shift_f10_opens_a_row_menu() {
        assert!(context_key(&Key::ContextMenu, false));
        assert!(context_key(&Key::F10, true));
        assert!(!context_key(&Key::F10, false));
        assert!(!context_key(&Key::Enter, true));
    }

    #[test]
    fn depth_order_builds_real_branches_and_truthful_descendant_counts() {
        let branches = branch_rows(&agents());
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
            rsx! { AgentTreeBranch {
                prefix: "tree", branch: branch_rows(&agents()).remove(0),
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
            let mut rows = vec![agents().remove(0)];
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

    const STATUSES: [AgentStatus; 4] = [
        AgentStatus::Working,
        AgentStatus::Idle,
        AgentStatus::Reconnecting,
        AgentStatus::Error,
    ];

    #[test]
    fn only_working_avatars_mount_execution_orbits() {
        let html = render(|| {
            let agent = agents().remove(0);
            rsx! {
                for status in STATUSES {
                    div { "data-case": status.class(),
                        AgentAvatar { agent: AgentRow { status, ..agent.clone() } }
                    }
                }
            }
        });
        for status in STATUSES {
            let marker = format!("data-case=\"{}\"", status.class());
            let section = html
                .split(&marker)
                .nth(1)
                .unwrap()
                .split("</div>")
                .next()
                .unwrap();
            assert_eq!(
                section.matches("viewBox=\"0 0 72 60\"").count(),
                if status == AgentStatus::Working { 2 } else { 0 }
            );
            assert!(section.contains(&format!("ui-shell-avatar-{}", status.class())));
        }
    }
    #[test]
    fn uploaded_photo_keeps_status_orbits_and_full_accessible_row_name() {
        let html = render(|| {
            let mut agent = agents().remove(0);
            agent.name = "Ship agent spawn time statistics and preserve the complete title".into();
            agent.avatar_src = Some("/api/v1/files/photo.png".into());
            rsx! { AgentNavRow { prefix: "test", agent, selected: true, on_intent: |_| {} } }
        });
        assert!(html.contains("aria-label=\"Ship agent spawn time statistics and preserve the complete title · Working\""));
        assert!(html.contains("src=\"/api/v1/files/photo.png\""));
        assert!(html.contains("alt=\"\""));
        assert!(html.contains("ui-shell-avatar-working"));
        assert!(html.contains("ui-shell-avatar-image"));
        assert!(html.contains("ui-shell-orbit-front") && html.contains("ui-shell-orbit-back"));
        assert_eq!(html.matches("viewBox=\"0 0 72 60\"").count(), 2);
        assert!(html.contains("ui-shell-agent-name-copy"));
        assert!(!html.contains("ui-shell-avatar-glyph"));
    }

    #[test]
    fn disconnected_row_says_stale_without_claiming_another_state() {
        let html = render(|| {
            let agent = AgentRow {
                stale: true,
                ..agents().remove(0)
            };
            rsx! { AgentNavRow { prefix: "test", agent, selected: false, on_intent: |_| {} } }
        });
        assert!(html.contains("aria-label=\"Atlas · Working · stale\""));
        assert!(html.contains("data-stale=\"true\""));
        for claim in ["Paused", "Blocked", "Finished"] {
            assert!(!html.contains(claim), "{claim}");
        }
    }

    #[test]
    fn every_menu_action_keeps_its_icon_and_only_stop_is_dangerous() {
        let html = render(|| {
            rsx! {
                for favorite in [false, true] {
                    AgentContextMenu { id: "menu-{favorite}", on_intent: |_| {},
                        model: AgentMenuModel { x: 20., y: 80., header: HeaderModel {
                            agent: AgentRow { status: AgentStatus::Error, favorite, ..agents().remove(0) },
                            capabilities: AgentCapabilities { loadout: true, ask: true, stop: true, duplicate: true, delete: true, retry: true, favorite: true, avatar: true },
                            busy: false, error: None,
                        } },
                    }
                }
            }
        });
        let actions = [
            ("Open conversation", "↗", false),
            ("Favorite", "☆", false),
            ("Remove favorite", "★", false),
            ("Loadout", "ⓘ", false),
            ("Ask agent", "?", false),
            ("Stop", "■", true),
            ("Retry", "↻", false),
            ("Duplicate", "⑂", false),
            ("Edit avatar", "◉", false),
        ];
        for (label, icon, danger) in actions {
            let item = html
                .split("<button")
                .find(|button| button.contains(&format!("<span>{label}</span>")))
                .unwrap_or_else(|| panic!("{label} missing"));
            assert!(
                item.contains(&format!("data-danger=\"{danger}\"")),
                "{label}"
            );
            assert!(
                item.contains(&format!("aria-hidden=\"true\">{icon}</span>")),
                "{label}"
            );
        }
    }
}
