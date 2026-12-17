//! Production binary adapters within the EXISTING authenticated App/context tree.
//! Main mounts this tree only after all adapters replace the scaffold.
mod configuration;
mod contract;
mod conversation;
mod management;
mod navigation;
mod rail;
mod shortcuts;
pub(crate) mod work;

// Browsers opt in by query. Native desktop windows default to this shell.
pub(crate) const ADAPTERS_READY: bool = true;

use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{
    use_agent_switch, AgentAction, ShellFrame, ShellIntent, SwitchSelection,
    APPROVED_PLANET_MOTION, APPROVED_PLANET_STILL,
};
use saturn_app_client::ui::UiTheme;

/// The desktop marker only selects presentation, never authentication.
pub(crate) fn requested() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return false;
        };
        let Ok(search) = window.location().search() else {
            return false;
        };
        shell_requested(&search, crate::bindings::platform().0)
    }
    #[cfg(not(target_arch = "wasm32"))]
    false
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn shell_requested(search: &str, desktop: bool) -> bool {
    let mut params = search.trim_start_matches('?').split('&');
    params.clone().any(|p| p == "ui-production=1")
        || (desktop && !params.any(|p| p == "ui-production=0"))
}

#[component]
pub(crate) fn ProductionRoot() -> Element {
    // All hooks are unconditional; the existing App is the only context/bootstrap.
    let preferences = use_context::<Signal<crate::models::UiState>>();
    let keymap = use_context::<Signal<crate::models::Keymap>>();
    let font_scale = preferences.read().agent_panel_font_scale.clamp(0.5, 2.0);
    let show_hints = preferences.read().show_hotkey_hints;
    let chat_width = crate::settings::chat_width(preferences.read().chat_width);
    let launcher_hint = keymap
        .read()
        .binding(crate::models::Action::ToggleAgentLauncher)
        .display();
    let user = use_context::<Signal<crate::models::CurrentUserState>>();
    let mut graph = use_context::<Signal<crate::models::GraphState>>();
    let mut create_resolver = use_signal(|| {
        Callback::new(|_: contract::CreateTarget| Some(contract::CreateOptions::default()))
    });
    let mut create_committed = use_signal(|| EventHandler::new(|_: contract::CreateCommitted| {}));
    let mut resume_route = use_signal(|| EventHandler::new(|_: ShellIntent| {}));
    let mut reconciled_management = use_signal(|| None::<management::ManagementCommitted>);
    let mut file_navigation = use_signal(|| EventHandler::new(|_: ShellIntent| {}));
    let mut slash_skills = use_signal(|| None);
    let model_writes = use_signal(std::collections::HashSet::new);
    let chat = conversation::use_conversation(
        create_resolver,
        create_committed,
        file_navigation,
        slash_skills,
        model_writes,
    );
    let dock = work::use_dock();
    let (mut nav, launcher_snapshot) =
        navigation::use_navigation(chat.needs_you.clone(), dock.on_left());
    let mut launcher_creation = use_signal(LauncherCreation::default);
    let mut direct_create_revision = use_signal(|| 0u64);
    nav.navigation.launcher_create = true;
    nav.navigation.launcher_pending = launcher_creation.read().pending;
    nav.navigation.launcher_error = (launcher_creation.read().name
        == nav.navigation.launcher_query.trim())
    .then(|| launcher_creation.read().error.clone())
    .flatten();
    let mut creation_serial = use_signal(|| 0u64);
    use_effect(move || {
        let owner = user.read().user.as_ref().map(|user| user.id.clone());
        if !launcher_creation.peek().owner.is_empty()
            && owner.as_deref() != Some(launcher_creation.peek().owner.as_str())
        {
            creation_serial += 1;
            launcher_creation.set(LauncherCreation::default());
        }
    });
    nav.navigation.recent_sent = rail::use_rail_data();
    let on_management_committed =
        use_callback(move |completion: management::ManagementCommitted| {
            // The leaf has already rechecked its session. The sole selection owner
            // still waits for canonical graph liveness rather than optimistic removal.
            if user
                .peek()
                .user
                .as_ref()
                .is_some_and(|current| current.id == completion.session.user_id)
            {
                reconciled_management.set(Some(completion));
            }
        });
    let config = configuration::use_configuration_with_controls(
        chat.create.clone(),
        chat.files.clone(),
        chat.model_picker_ready,
        model_writes,
        on_management_committed,
        use_callback(move |intent| resume_route.peek().call(intent)),
    );
    if *slash_skills.peek() != config.slash_skills {
        slash_skills.set(config.slash_skills.clone());
    }
    create_resolver.set(config.resolve_create);
    create_committed.set(config.on_create_committed);
    nav.navigation.can_manage_agents = user.read().user.is_some();
    if let Some(header) = nav.header.as_mut() {
        header.capabilities.delete = header.capabilities.loadout;
        header.capabilities.avatar = header.capabilities.loadout;
    }
    if let Some(menu) = nav.navigation.agent_menu.as_mut() {
        menu.header.capabilities.delete = menu.header.capabilities.loadout;
        menu.header.capabilities.avatar = menu.header.capabilities.loadout;
    }
    let on_chat = chat.on_shell_intent;
    let on_nav = nav.on_shell_intent;
    let on_config = config.on_shell_intent;
    let on_management = config.on_management;
    let request_composer_focus = chat.request_composer_focus;
    let select = use_callback(move |(id, user_selection): SwitchSelection| {
        on_nav.call(ShellIntent::SelectAgent(id.clone()));
        on_chat.call(ShellIntent::SelectAgent(id.clone()));
        if user_selection {
            request_composer_focus.call(id);
        }
    });
    // Guarded selections reach dispatch only after the Loadout guard admits them,
    // so the glass (Work map picks only) starts once the user has continued. A
    // Work map pick the guard holds is remembered so its resume still glides;
    // any newer request drops it.
    let switch = use_agent_switch("production-shell", select);
    let mut held_work_map_pick = use_hook(|| CopyValue::new(None::<String>));
    let reduced_motion = config.reduced_motion;
    let create_navigation_guard = config.request_navigation;
    let dispatch =
        use_callback(move |(intent, user_selection): (ShellIntent, bool)| {
            if let ShellIntent::AgentAction { agent_id, .. } = &intent {
                if preferences.peek().selected_node.as_ref() != Some(agent_id) {
                    on_chat.call(ShellIntent::SelectAgent(agent_id.clone()));
                    on_nav.call(ShellIntent::SelectAgent(agent_id.clone()));
                }
            }
            match intent {
                ShellIntent::SelectAgent(id) => {
                    let current = preferences.peek().selected_node.clone();
                    if !switch.request(
                        id.clone(),
                        user_selection,
                        current.as_deref(),
                        reduced_motion,
                    ) {
                        select.call((id, user_selection));
                    }
                }
                ShellIntent::CreateAgentNamed(name) => {
                    let name = name.trim().to_owned();
                    let Some(owner) = user.peek().user.as_ref().map(|user| user.id.clone()) else {
                        return;
                    };
                    if name.is_empty() || launcher_creation.peek().pending {
                        return;
                    }
                    let selected = preferences.peek().selected_node.clone();
                    let activation = launcher_snapshot.call(());
                    if !launcher_create_matches(&name, &activation) {
                        return;
                    }
                    creation_serial += 1;
                    let serial = *creation_serial.peek();
                    launcher_creation.set(LauncherCreation {
                        owner: owner.clone(),
                        name: name.clone(),
                        pending: true,
                        ..Default::default()
                    });
                    spawn(async move {
                        // Recheck immediately before the side effect, not just when
                        // the event scheduled this task or after the response.
                        if !user.try_peek().is_ok_and(|user| {
                            user.user.as_ref().is_some_and(|user| user.id == owner)
                        }) || !creation_serial
                            .try_peek()
                            .is_ok_and(|current| *current == serial)
                            || launcher_snapshot.call(()) != activation
                            || preferences.peek().selected_node != selected
                        {
                            if creation_serial
                                .try_peek()
                                .is_ok_and(|current| *current == serial)
                            {
                                launcher_creation.set(LauncherCreation::default());
                            }
                            return;
                        }
                        let response = crate::net::api::create_agent(&name, None, None, None).await;
                        if !user.try_peek().is_ok_and(|user| {
                            user.user.as_ref().is_some_and(|user| user.id == owner)
                        }) {
                            return;
                        }
                        if !creation_serial
                            .try_peek()
                            .is_ok_and(|current| *current == serial)
                        {
                            return;
                        }
                        if !launcher_creation.try_peek().is_ok_and(|state| {
                            state.owner == owner && state.name == name && state.pending
                        }) {
                            return;
                        }
                        match response {
                            Ok(response) => {
                                let id = response.id;
                                let mut node = crate::models::AgentNode::new(
                                    id.clone(),
                                    response.title.unwrap_or(name),
                                    None,
                                    None,
                                    None,
                                );
                                node.prompt_addendum = response.system_prompt;
                                node.model = response.model;
                                node.model_tier = response.model_tier;
                                node.model_binding_edited = false;
                                node.reasoning_effort = response.reasoning_effort;
                                node.skill_scout_model = response.skill_scout_model;
                                node.skill_scout_reasoning_effort =
                                    response.skill_scout_reasoning_effort;
                                node.config_loaded = true;
                                graph.write().nodes.entry(id.clone()).or_insert(node);
                                {
                                    let mut state = launcher_creation.write();
                                    state.pending = false;
                                }
                                if activation.1
                                    && launcher_snapshot.call(()) == activation
                                    && preferences.peek().selected_node == selected
                                    && create_navigation_guard
                                        .call(ShellIntent::SelectAgent(id.clone()))
                                {
                                    direct_create_revision += 1;
                                    select.call((id, true));
                                }
                            }
                            Err(error) => {
                                let mut state = launcher_creation.write();
                                state.pending = false;
                                state.error = Some(format!("Could not create agent: {error}"));
                            }
                        }
                    });
                }
                ShellIntent::CreateAgent => {
                    // C/+ enters optional pre-create configuration; only chat's creator
                    // later allocates an id. New chat itself remains frictionless.
                    on_chat.call(ShellIntent::NewChat);
                    on_config.call(ShellIntent::CreateAgent);
                }
                ShellIntent::ManageAgents | ShellIntent::Files => on_config.call(intent),
                ShellIntent::AgentAction {
                    agent_id,
                    action: AgentAction::Avatar,
                } => on_management.call(management::ManagementIntent::EditAvatar(agent_id)),
                ShellIntent::AgentAction {
                    agent_id,
                    action: AgentAction::Delete,
                } => on_management.call(management::ManagementIntent::Terminate(vec![agent_id])),
                ShellIntent::NewChat
                | ShellIntent::FilesGoToMessage { .. }
                | ShellIntent::OpenRequest { .. }
                | ShellIntent::AgentAction {
                    action: AgentAction::Ask,
                    ..
                } => on_chat.call(intent),
                ShellIntent::Settings
                | ShellIntent::CloseLoadout
                | ShellIntent::AgentAction {
                    action: AgentAction::Loadout,
                    ..
                } => on_config.call(intent),
                _ => on_nav.call(intent),
            }
        });
    // A resumed guard action was already admitted after explicit discard. Do not
    // send it through the guard a second time or select behind the user's dialog.
    resume_route.set(use_callback(move |intent: ShellIntent| {
        let held = held_work_map_pick.write().take();
        if resumes_held_pick(&intent, held.as_deref()) {
            switch.from_work_map(|| dispatch.call((intent, true)));
        } else {
            dispatch.call((intent, true));
        }
    }));
    let request_navigation = config.request_navigation;
    let route = use_callback(move |intent: ShellIntent| {
        if let ShellIntent::CreateAgentNamed(name) = &intent {
            if !launcher_create_matches(name, &launcher_snapshot.call(())) {
                return;
            }
        }
        held_work_map_pick.write().take();
        if request_navigation.call(intent.clone()) {
            dispatch.call((intent, true));
        }
    });
    file_navigation.set(route);
    let request = use_callback(move |(intent, user_selection): (ShellIntent, bool)| {
        if let ShellIntent::CreateAgentNamed(name) = &intent {
            if !launcher_create_matches(name, &launcher_snapshot.call(())) {
                return false;
            }
        }
        let work_map = switch.on_work_map();
        held_work_map_pick.write().take();
        if request_navigation.call(intent.clone()) {
            dispatch.call((intent, user_selection));
            true
        } else {
            held_work_map_pick.set(held_pick(work_map, &intent));
            false
        }
    });
    navigation::routes::use_routes(request);
    let available = use_callback(move |id: String| {
        user.read().user.is_some()
            && graph
                .read()
                .nodes
                .get(&id)
                .is_some_and(|node| node.status != crate::models::AgentStatus::Terminated)
    });
    let navigate = use_callback(move |id: String| {
        if !available.call(id.clone()) {
            return false;
        }
        request.call((ShellIntent::SelectAgent(id), true))
    });
    crate::components::shell::use_toast_route(navigate);
    use_context_provider(|| saturn_app_client::ui::markdown::AgentChatLinks {
        available,
        navigate,
    });
    use_effect(move || {
        let current_user = user.read().user.as_ref().map(|user| user.id.clone());
        let selected = preferences.read().selected_node.clone();
        let graph = graph.read();
        let pending = reconciled_management.read().clone();
        let Some(pending) = pending else {
            return;
        };
        if current_user.as_deref() != Some(&pending.session.user_id)
            || selected != pending.selected_at_request
        {
            reconciled_management.set(None);
            return;
        }
        let Some(id) = selected.filter(|id| pending.affected_ids.contains(id)) else {
            return;
        };
        if graph
            .nodes
            .get(&id)
            .is_none_or(|node| node.status == crate::models::AgentStatus::Terminated)
        {
            reconciled_management.set(None);
            on_chat.call(ShellIntent::NewChat);
        }
    });
    let (work_map, workspace) = work::use_slots(dock, switch, navigate);
    let on_unhandled_escape = shortcuts::use_shortcuts(shortcuts::Routes {
        chat: route,
        navigation: route,
        configuration: route,
        selected: nav.navigation.selected_agent.clone(),
        menu_open: nav.header.as_ref().is_some_and(|h| h.menu_open),
        launcher_open: nav.navigation.launcher_open,
        loadout_open: config.loadout_open,
    });
    rsx! {
        UiTheme {
            div { "data-production-ui": "opt-in",
                onwheel: saturn_app_client::scenes::column_wheel,
                // Shared foundation owns tokens/controls; this host owns only
                // the viewport bound required by percentage-height Shell.
                style: "height:100dvh;min-height:0;width:100%;overflow:hidden;--cv-scale:{font_scale};--ui-chat-width:{chat_width}px",
                "data-hotkey-hints": show_hints.to_string(),
                ShellFrame {
            direct_create_revision: *direct_create_revision.read(),
                id: "production-shell", navigation: nav.navigation, header: nav.header,
                workspace,
                sidebar: nav.sidebar, canvases: nav.canvases, phase: chat.phase, operation: chat.operation,
                planet_src: APPROVED_PLANET_MOTION.to_string(),
                planet_still_src: APPROVED_PLANET_STILL.to_string(),
                reduced_motion: config.reduced_motion, loadout_open: config.loadout_open,
                conversation: chat.history, composer: rsx! { {work_map} {chat.composer} {config.agent_picker} }, loadout: config.loadout,
                on_intent: route, switch,
                keyboard_shortcuts: false, launcher_hint, show_hotkey_hints: show_hints, on_unhandled_escape,
            }
            {chat.overlays}
            {nav.overlays}
            {config.overlays}
            }
        }
    }
}

/// The selection a guard-held request should resume with the glass: Work map
/// agent picks only.
fn held_pick(work_map: bool, intent: &ShellIntent) -> Option<String> {
    match intent {
        ShellIntent::SelectAgent(id) if work_map => Some(id.clone()),
        _ => None,
    }
}

/// Does an admitted guard resume continue the held Work map pick?
fn resumes_held_pick(intent: &ShellIntent, held: Option<&str>) -> bool {
    matches!((intent, held), (ShellIntent::SelectAgent(id), Some(held)) if id == held)
}

#[cfg(test)]
mod tests {
    use super::{held_pick, resumes_held_pick, shell_requested, ShellIntent};

    #[test]
    fn named_create_requires_the_live_open_matching_query() {
        assert!(super::launcher_create_matches(
            "Orchid",
            &(2, true, " Orchid ".into())
        ));
        assert!(!super::launcher_create_matches(
            "Orchid",
            &(2, false, "Orchid".into())
        ));
        assert!(!super::launcher_create_matches(
            "Orchid",
            &(2, true, "Other".into())
        ));
        assert!(!super::launcher_create_matches(" ", &(2, true, " ".into())));
    }
    #[test]
    fn guarded_work_map_pick_resumes_with_the_glass_and_rail_pick_does_not() {
        let pick = |id: &str| ShellIntent::SelectAgent(id.to_owned());
        assert_eq!(
            held_pick(true, &pick("juniper")).as_deref(),
            Some("juniper")
        );
        assert_eq!(held_pick(false, &pick("juniper")), None);
        assert_eq!(held_pick(true, &ShellIntent::NewChat), None);
        assert!(resumes_held_pick(&pick("juniper"), Some("juniper")));
        assert!(!resumes_held_pick(&pick("juniper"), None));
        assert!(!resumes_held_pick(&pick("atlas"), Some("juniper")));
        assert!(!resumes_held_pick(&ShellIntent::NewChat, Some("juniper")));
    }
    #[test]
    fn desktop_defaults_to_production_even_after_navigation() {
        assert!(shell_requested("", true));
        assert!(shell_requested("?other=1", true));
        assert!(!shell_requested("?ui-production=0", true));
    }

    #[test]
    fn browser_requires_explicit_query_opt_in() {
        for value in [
            "",
            "?ui-gallery=1",
            "?ui-production=0",
            "?not-ui-production=1",
            "?ui-production=11",
        ] {
            assert!(!shell_requested(value, false), "{value}");
        }
        assert!(shell_requested("?ui-production=1", false));
        assert!(shell_requested("?other=1&ui-production=1", false));
    }
}

#[cfg(test)]
mod callback_tests;

#[derive(Clone, Default, PartialEq)]
struct LauncherCreation {
    owner: String,
    name: String,
    pending: bool,
    error: Option<String>,
}

fn launcher_create_matches(name: &str, activation: &(u64, bool, String)) -> bool {
    activation.1 && !name.trim().is_empty() && activation.2.trim() == name.trim()
}
