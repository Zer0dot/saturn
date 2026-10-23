//! Opt-in binary adapters within the EXISTING authenticated App/context tree.
//! Main mounts this tree only after all adapters replace the scaffold.
mod configuration;
mod contract;
mod conversation;
mod navigation;
mod shortcuts;

// Every real adapter is integrated. Still opt-in behind compile feature and
// explicit query; legacy remains default and no rollout is implied.
pub(crate) const ADAPTERS_READY: bool = true;

use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{
    AgentAction, ShellFrame, ShellIntent, APPROVED_PLANET_MOTION, APPROVED_PLANET_STILL,
};
use saturn_app_client::ui::UiTheme;

/// Explicit opt-in, never a replacement for auth or a separate App bootstrap.
#[allow(dead_code)]
pub(crate) fn requested() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return false;
        };
        let Ok(search) = window.location().search() else {
            return false;
        };
        query_requested(&search)
    }
    #[cfg(not(target_arch = "wasm32"))]
    false
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn query_requested(search: &str) -> bool {
    search
        .trim_start_matches('?')
        .split('&')
        .any(|p| p == "ui-production=1")
}

#[allow(dead_code)]
#[component]
pub(crate) fn ProductionRoot() -> Element {
    // All hooks are unconditional; the existing App is the only context/bootstrap.
    let chat = conversation::use_conversation();
    let nav = navigation::use_navigation(chat.needs_you.clone());
    let config = configuration::use_configuration();
    let on_chat = chat.on_shell_intent;
    let on_nav = nav.on_shell_intent;
    let on_config = config.on_shell_intent;
    let on_unhandled_escape = shortcuts::use_shortcuts(shortcuts::Routes {
        chat: on_chat,
        navigation: on_nav,
        configuration: on_config,
        selected: nav.navigation.selected_agent.clone(),
        menu_open: nav.header.as_ref().is_some_and(|h| h.menu_open),
        launcher_open: nav.navigation.launcher_open,
        loadout_open: config.loadout_open,
    });
    let route = move |intent: ShellIntent| match intent {
        ShellIntent::SelectAgent(_) => {
            // Chat owns selection; navigation owns successful palette activation
            // even when the selected agent is already current.
            on_nav.call(intent.clone());
            on_chat.call(intent);
        }
        ShellIntent::NewChat
        | ShellIntent::CreateAgent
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
    };
    rsx! {
        UiTheme {
            div { "data-production-ui": "opt-in",
                // Shared foundation owns tokens/controls; this host owns only
                // the viewport bound required by percentage-height Shell.
                style: "height:100dvh;min-height:0;width:100%;overflow:hidden",
                ShellFrame {
                id: "production-shell", navigation: nav.navigation, header: nav.header,
                sidebar: nav.sidebar, phase: chat.phase, operation: chat.operation,
                planet_src: APPROVED_PLANET_MOTION.to_string(),
                planet_still_src: APPROVED_PLANET_STILL.to_string(),
                reduced_motion: config.reduced_motion, loadout_open: config.loadout_open,
                conversation: chat.history, composer: chat.composer, loadout: config.loadout,
                on_intent: route,
                keyboard_shortcuts: false, on_unhandled_escape,
            }
            {chat.overlays}
            {nav.overlays}
            {config.overlays}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::query_requested;
    #[test]
    fn production_is_explicit_query_opt_in_not_default_or_fixture_route() {
        for value in [
            "",
            "?ui-gallery=1",
            "?ui-production=0",
            "?not-ui-production=1",
            "?ui-production=11",
        ] {
            assert!(!query_requested(value), "{value}");
        }
        assert!(query_requested("?ui-production=1"));
        assert!(query_requested("?other=1&ui-production=1"));
    }
}
