mod data;
mod draft;
mod lifecycle;
mod transport;

use dioxus::prelude::*;
use saturn_app_client::surfaces::{
    loadout::{LoadoutCapabilities, LoadoutView, SharedEditor},
    settings::{Category, FormId, SettingsCapabilities, SettingsView},
    shell::{AgentAction, ShellIntent},
    EditorKind, EditorRequest,
};
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};

use super::contract::ConfigurationAdapter;
use crate::models::{
    CurrentUserState, GraphState, ModelsState, SkillLoadoutRevision, TierModelsState, UiState,
};
use data::{ConfigurationState, Destination};
use draft::SavePart;
use lifecycle::Target;
use transport::Context;

pub(super) fn use_configuration() -> ConfigurationAdapter {
    let state = use_signal(ConfigurationState::default);
    let context = Context {
        state,
        graph: use_context::<Signal<GraphState>>(),
        user: use_context::<Signal<CurrentUserState>>(),
        ui: use_context::<Signal<UiState>>(),
    };
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();
    let revision = use_context::<Signal<SkillLoadoutRevision>>();
    let reduced_motion = motion::use_reduced_motion();

    use_effect(move || {
        let user = context
            .user
            .read()
            .user
            .as_ref()
            .map(|user| user.id.clone());
        if state.peek().user != user {
            let mut state = state;
            let mut current = state.write();
            let mut life = current.life.clone();
            life.change_session();
            *current = ConfigurationState {
                life,
                user,
                ..Default::default()
            };
        }
    });
    use_effect(move || {
        let requested = context.ui.read().settings_modal_open;
        let ready = state.read().user.is_some();
        if requested && ready {
            let mut ui = context.ui;
            ui.write().settings_modal_open = false;
            context.navigate(Destination::Settings);
        }
    });
    use_effect(move || {
        let selected = context.ui.read().selected_node.clone();
        let open = state.peek().loadout;
        if open {
            if let Some(id) = selected {
                context.load_agent(id, false);
            }
        }
    });
    use_effect(move || {
        let _ = revision.read().0;
        let selected = context.ui.peek().selected_node.clone();
        if state.peek().loadout {
            if let Some(id) = selected {
                context.load_agent(id, true);
            }
        }
        if state.peek().settings.open {
            context.load_skills();
        }
    });

    let session = state.peek().life.session;
    let on_shell_intent = EventHandler::new(move |intent| {
        if !context.in_session(session) {
            return;
        }
        match intent {
            ShellIntent::Settings => {
                let destination = if context.state.peek().settings.open {
                    Destination::CloseSettings
                } else {
                    Destination::Settings
                };
                context.navigate(destination);
            }
            ShellIntent::CloseLoadout => context.navigate(Destination::CloseLoadout),
            ShellIntent::AgentAction {
                agent_id,
                action: AgentAction::Loadout,
            } => context.navigate(Destination::Loadout(agent_id)),
            _ => {}
        }
    });
    let on_settings = EventHandler::new(move |intent| {
        if context.in_session(session) {
            context.settings_intent(intent);
        }
    });
    let request_editor = EventHandler::new(move |request: EditorRequest| {
        if context.in_session(session) {
            context.navigate(Destination::Editor(request));
        }
    });

    let selected = context.ui.read().selected_node.clone();
    let snapshot = state.read();
    let loadout_open = snapshot.loadout;
    let loadout = if let Some((id, draft)) = selected
        .as_ref()
        .and_then(|id| snapshot.agents.get(id).map(|draft| (id, draft)))
    {
        let busy = snapshot.life.busy(&Target::Agent(id.clone()));
        let mut model = draft.project(id, &models.read(), &tiers.read(), busy);
        let inactive = context.graph.read().nodes.get(id).is_none_or(|node| {
            node.status == crate::models::AgentStatus::Terminated || node.is_ephemeral()
        });
        model.readonly |= inactive;
        let reset_disabled = !draft.hydrated || busy || !draft.dirty();
        let apply_disabled = !draft.hydrated
            || busy
            || inactive
            || draft.state == saturn_app_client::ui::EditorState::Conflict
            || draft
                .values
                .patch(&draft.baseline, draft.hydrated, SavePart::Configuration)
                .is_none();
        let on_loadout = EventHandler::new({
            let id = id.clone();
            move |intent| {
                if context.in_session(session) {
                    context.loadout_intent(id.clone(), intent);
                }
            }
        });
        let reset_id = id.clone();
        let save_id = id.clone();
        let refresh_id = id.clone();
        rsx! {
            LoadoutView { model, show_heading: false, on_intent: on_loadout,
                capabilities: LoadoutCapabilities {
                    role: false, fallback: false, keep_workspace: false,
                    integration_attach: false, integration_remove: false, integration_edit: false,
                    edit_kinds: Some(vec![EditorKind::Skill]), ..Default::default()
                }
            }
            div { class: "ui-actions",
                ActionButton { label: "Refresh Loadout", disabled: busy,
                    onclick: move |_| { if context.in_session(session) { context.load_agent(refresh_id.clone(), true); } } }
                ActionButton { label: "Reset agent configuration", disabled: reset_disabled,
                    onclick: move |_| { if context.in_session(session) { context.reset_agent(reset_id.clone()); } } }
                ActionButton { label: "Apply name, model and effort", disabled: apply_disabled, busy,
                    onclick: move |_| { if context.in_session(session) { context.save_agent(save_id.clone(), false); } } }
            }
            if !draft.hydrated && !draft.loading {
                ActionButton { label: "Retry Loadout", onclick: {
                    let id = id.clone(); move |_| { if context.in_session(session) { context.load_agent(id.clone(), true); } }
                } }
            }
        }
    } else {
        rsx! { p { "Select an existing agent to view its Loadout." } }
    };
    let mut settings_data = snapshot.settings.clone();
    if settings_data.category == Category::Skills {
        settings_data.load = saturn_app_client::surfaces::settings::LoadState::Ready;
    }
    let editor = snapshot.editor.clone();
    let guard = snapshot.life.guard.clone();
    let pending = snapshot.life.any_pending();
    drop(snapshot);

    let overlays = rsx! {
        SettingsView { data: settings_data, on_intent: on_settings, on_editor_request: request_editor,
            capabilities: SettingsCapabilities {
                categories: Some(vec![Category::Instructions, Category::Skills]),
                forms: Some(vec![FormId::Instructions]), inventory_create: false,
                inventory_associations: false, role_badge: false,
                tier_metadata: false, tier_fallback: false, ..Default::default()
            }
        }
        if let Some(model) = editor {
            SharedEditor { model: model.clone(), allow_agent_variant: false,
                allow_supporting_file_edit: false, allow_response_settings: false,
                on_intent: { let request = model.request.clone(); move |intent| { if context.in_session(session) { context.editor_intent(request.clone(), intent); } } }
            }
        }
        if let Some(target) = guard {
            DialogFrame { id: "production-configuration-close", title: "Unapplied changes", class: "loadout-dialog",
                on_close: move |_| { if context.in_session(session) { context.keep_editing(); } },
                p { "Keep editing, or discard changes for this configuration only." }
                if pending { p { role: "status", "A save is still pending. Discard is unavailable until it finishes." } }
                div { class: "ui-actions",
                    ActionButton { label: "Keep editing", onclick: move |_| { if context.in_session(session) { context.keep_editing(); } } }
                    ActionButton { label: "Discard and continue", tone: ButtonTone::Danger, disabled: pending,
                        onclick: { let target = target.clone(); move |_| { if context.in_session(session) { context.discard(target.clone()); } } } }
                }
            }
        }
    };
    ConfigurationAdapter {
        loadout,
        overlays,
        loadout_open,
        reduced_motion,
        on_shell_intent,
    }
}

mod motion;
