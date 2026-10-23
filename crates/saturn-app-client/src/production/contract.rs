//! Binary-only adapter composition contract. No fixture or second transport owner.
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{
    HeaderModel, NavigationModel, NeedsYouRow, ShellIntent, SidebarState, StartOperation,
    StartPhase,
};

/// Conversation is the sole owner of selection/request targeting and first send.
/// Slots use real adapter models/handlers; never the fixture controllers.
pub(super) struct ConversationAdapter {
    pub history: Element,
    pub composer: Element,
    pub overlays: Element,
    pub phase: StartPhase,
    pub operation: StartOperation,
    pub needs_you: Vec<NeedsYouRow>,
    pub on_shell_intent: EventHandler<ShellIntent>,
}

/// Graph projection plus presentation-local state. No callback submission store.
pub(super) struct NavigationAdapter {
    pub navigation: NavigationModel,
    pub header: Option<HeaderModel>,
    pub sidebar: SidebarState,
    pub overlays: Element,
    pub on_shell_intent: EventHandler<ShellIntent>,
}

/// One owner for Settings / per-agent Loadout / shared-editor draft lifecycle.
pub(super) struct ConfigurationAdapter {
    pub loadout: Element,
    pub overlays: Element,
    pub loadout_open: bool,
    pub reduced_motion: bool,
    pub on_shell_intent: EventHandler<ShellIntent>,
}
