mod agent_picker;
mod connections;
mod data;
mod deep_link;
mod draft;
mod integrations;
mod lifecycle;
mod members;
mod motion;
mod personal;
mod precreate;
mod providers;
pub(super) mod sections;
mod skills;
mod tool_approval;
mod transport;

use dioxus::prelude::*;
use saturn_app_client::surfaces::{
    loadout::{CommitMode, LoadoutCapabilities, LoadoutView, SharedEditor},
    settings::{
        tool_approval::{ToolApprovalIntent, ToolApprovalRefresh, ToolApprovalView},
        Category, FormId, SettingsCapabilities, SettingsIntent, SettingsView,
    },
    shell::{AgentAction, ShellIntent},
    EditorKind, EditorRequest,
};
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};

use super::contract::{ConfigurationAdapter, CreateControls};
use super::management::{self, contract::ManagementCommitted};
use crate::models::{
    CurrentUserState, GraphState, IntegrationsState, ModelsState, SkillLoadoutRevision,
    TierModelsState, UiState,
};
use crate::production::navigation::projection::visible;
use data::{ConfigurationState, Destination};
use draft::SavePart;
use lifecycle::Target;
use transport::Context;

pub(super) fn use_configuration_with_controls(
    create: CreateControls,
    files: Element,
    model_picker_ready: Callback<String, bool>,
    model_writes: Signal<std::collections::HashSet<String>>,
    on_management_committed: EventHandler<ManagementCommitted>,
    on_navigate: EventHandler<ShellIntent>,
) -> ConfigurationAdapter {
    let state = use_signal(ConfigurationState::default);
    let mut section_coordinator = use_signal(sections::SectionCoordinator::default);
    let context = Context {
        state,
        agent_reads: use_signal(Default::default),
        sections: section_coordinator,
        on_navigate,
        graph: use_context::<Signal<GraphState>>(),
        user: use_context::<Signal<CurrentUserState>>(),
        ui: use_context::<Signal<UiState>>(),
        toasts: use_context::<Signal<crate::models::ToastState>>(),
    };
    integrations::use_communication_grant(context);
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();
    let revision = use_context::<Signal<SkillLoadoutRevision>>();
    let integrations = use_context::<Signal<IntegrationsState>>();
    let reduced_motion = motion::use_reduced_motion();

    use_effect(move || {
        let user = context
            .user
            .read()
            .user
            .as_ref()
            .map(|user| user.id.clone());
        if state.peek().user != user {
            let mut reads = context.agent_reads;
            reads.write().clear();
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
    let selected_agent = agent_selection(context.ui, state);
    let history = use_context::<Signal<crate::models::HistoryStreamState>>();
    use_effect(move || {
        let (selected, user, _) = selected_agent();
        let Some((id, _)) = selected.zip(user) else {
            return;
        };
        let now = crate::models::history_now_ms();
        let session = history.peek().session_epoch;
        // Never suppress an explicit refresh or an SSE invalidation below.
        if history.peek().connected
            && !state.peek().loadout
            && state
                .peek()
                .agents
                .get(&id)
                .is_some_and(|draft| draft.warm_for_selection(session, now))
        {
            return;
        }
        if context.try_load_agent(id.clone(), true) {
            let mut state = state;
            if let Some(draft) = state.write().agents.get_mut(&id) {
                draft.selection_read = Some((session, now));
            };
        }
    });
    use_effect(move || {
        let _ = revision.read().0;
        if state.peek().settings.open {
            context.load_skills();
        }
    });

    // Peer PUTs invalidate even without a title change; deferred reads replay.
    let mut configuration_seen =
        use_signal(std::collections::HashMap::<(String, String), (u64, u64, u32)>::new);
    use_effect(move || {
        let selected = context.ui.read().selected_node.clone();
        let current = state.read();
        let Some((id, user)) = selected.zip(current.user.clone()) else {
            return;
        };
        let remote_revision = (
            crate::net::sse::agent_configuration_revision(&id),
            integrations
                .read()
                .invalidations
                .get(&id)
                .copied()
                .unwrap_or_default(),
            revision.read().0,
        );
        let key = (user, id.clone());
        // The composer also consumes this cache while Loadout is closed.
        if !lifecycle::needs_agent_refresh(
            remote_revision,
            configuration_seen.peek().get(&key),
            current.life.busy(&Target::Agent(id.clone())),
            current.agents.get(&id).is_some_and(|draft| draft.loading)
                || context.agent_reads.read().contains_key(&id),
        ) {
            return;
        }
        drop(current);
        if context.try_load_agent(id, true) {
            configuration_seen.write().insert(key, remote_revision);
        }
    });
    let mut skill_editor_seen = use_signal(std::collections::HashMap::<(String, String), u32>::new);
    use_effect(move || {
        let remote_revision = revision.read().0;
        let current = state.read();
        let Some((user, editor)) = current.user.as_ref().zip(current.editor.as_ref()) else {
            return;
        };
        let key = (user.clone(), editor.request.item_id.clone());
        if remote_revision == 0
            || editor.request.kind != saturn_app_client::surfaces::EditorKind::Skill
            || editor.loading
            || current
                .life
                .busy(&Target::Skill(editor.request.item_id.clone()))
            || skill_editor_seen.peek().get(&key) == Some(&remote_revision)
        {
            return;
        }
        let request = editor.request.clone();
        drop(current);
        skill_editor_seen.write().insert(key, remote_revision);
        context.refresh_skill_editor(request);
    });

    let is_current = use_callback(move |expected: sections::SectionSession| {
        context.in_session(expected.epoch)
            && context.state.peek().user.as_ref() == Some(&expected.user_id)
    });
    let current = state.read();
    let section_input = sections::SectionsInput {
        session: current
            .user
            .clone()
            .map(|user_id| sections::SectionSession {
                user_id,
                epoch: current.life.session,
            }),
        active: current.settings.open.then_some(current.settings.category),
        is_current,
    };
    drop(current);
    let sign_out = use_callback(move |_| {
        if context.in_session(state.peek().life.session) {
            context.navigate(Destination::SignOut);
        }
    });
    let loadout_agent = context
        .ui
        .read()
        .selected_node
        .clone()
        .filter(|_| state.read().loadout);
    let personal = personal::use_personal(
        section_input.clone(),
        sign_out,
        state.read().signing_out,
        loadout_agent,
    );
    let precreate = precreate::use_precreate(section_input.clone(), create);
    let management = management::use_management(section_input.clone(), on_management_committed);
    let members = members::use_members(section_input.clone());
    let provider_sections = providers::use_sections(section_input.clone());
    let approval = tool_approval::use_tool_approval(section_input);
    let section_targets: Vec<_> = personal
        .targets
        .iter()
        .chain(provider_sections.targets.iter())
        .chain(approval.targets.iter())
        .chain(precreate.targets.iter())
        .chain(management.targets.iter())
        .cloned()
        .collect();
    use_effect(use_reactive((&section_targets,), move |(targets,)| {
        let guard = state.peek().section_guard.clone();
        if let Some(id) = guard {
            if targets
                .iter()
                .find(|target| target.id == id)
                .is_some_and(|target| !target.blocks_close() && target.error.is_none())
            {
                let mut state = state;
                let mut current = state.write();
                current.section_guard = None;
                current.deferred = None;
            }
        }
    }));
    section_coordinator.set(sections::SectionCoordinator {
        readers: vec![
            personal.read_targets,
            provider_sections.read_targets,
            approval.read_targets,
            precreate.read_targets,
            management.read_targets,
        ],
        guards: vec![
            personal.on_guard,
            provider_sections.on_guard,
            approval.on_guard,
            precreate.on_guard,
            management.on_guard,
        ],
    });

    let mut deep_link = use_signal(deep_link::requested);
    use_effect(move || {
        let signed_in = context.user.read().user.is_some() && state.read().user.is_some();
        if signed_in && context.session_ready() {
            let category = *deep_link.peek();
            if let Some(category) = category {
                deep_link.set(None);
                context.navigate(Destination::SettingsCategory(category));
            }
        }
    });

    let session = state.peek().life.session;
    let open_precreate = precreate.on_open;
    let on_shell_intent = use_callback(move |intent| {
        if !context.in_session(session) {
            return;
        }
        match intent {
            ShellIntent::CreateAgent => open_precreate.call(()),
            ShellIntent::Files => context.navigate(Destination::SettingsCategory(Category::Files)),
            ShellIntent::ManageAgents => {
                context.navigate(Destination::SettingsCategory(Category::Agents))
            }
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
    let on_settings = use_callback(move |intent| {
        if context.in_session(session) {
            context.settings_intent(intent);
        }
    });
    let request_editor = use_callback(move |request: EditorRequest| {
        if context.in_session(session) {
            context.navigate(Destination::Editor(request));
        }
    });

    let selected = context.ui.read().selected_node.clone();
    let loadout_id = selected.clone();
    let on_loadout = use_callback(move |intent| {
        if let Some(id) = &loadout_id {
            if context.in_session(session) {
                context.loadout_intent(id.clone(), intent);
            }
        }
    });
    let name_id = selected.clone();
    let on_apply_name = use_callback(move |_| {
        if let Some(id) = &name_id {
            if context.in_session(session) {
                context.save_agent(id.clone(), SavePart::Name);
            }
        }
    });
    let snapshot = state.read();
    let loadout_open = snapshot.loadout;
    let loadout = if let Some((id, draft)) = selected
        .as_ref()
        .and_then(|id| snapshot.agents.get(id).map(|draft| (id, draft)))
    {
        let busy = snapshot.life.busy(&Target::Agent(id.clone()));
        let mut model = draft.project(
            id,
            &models.read(),
            &tiers.read(),
            busy,
            personal.scout_models.as_ref(),
        );
        let inactive = context
            .graph
            .read()
            .nodes
            .get(id)
            .is_none_or(|node| !visible(node));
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
        let name_can_apply = !busy
            && !inactive
            && draft.state != saturn_app_client::ui::EditorState::Conflict
            && draft
                .values
                .patch(&draft.baseline, draft.hydrated, SavePart::Name)
                .is_some();
        let reset_id = id.clone();
        let save_id = id.clone();
        let refresh_id = id.clone();
        let refresh_scouts = personal.refresh_scouts;
        let unapplied = draft.dirty() || busy;
        rsx! {
            LoadoutView { model, show_heading: false, on_intent: on_loadout, name_can_apply,
                on_apply_name, unapplied,
                footer: rsx! {
                    div { class: "ui-actions",
                        ActionButton { label: "Reset agent configuration", disabled: reset_disabled,
                            onclick: move |_| { if context.in_session(session) { context.reset_agent(reset_id.clone()); } } }
                        ActionButton { label: "Apply name, model and effort", disabled: apply_disabled, busy,
                            onclick: move |_| { if context.in_session(session) { context.save_agent(save_id.clone(), SavePart::Configuration); } } }
                    }
                },
                capabilities: LoadoutCapabilities {
                    role: false, fallback: false, keep_workspace: false,
                    integration_attach: true, integration_remove: true, integration_edit: true,
                    edit_kinds: Some(vec![EditorKind::Skill, EditorKind::Http]), ..Default::default()
                }
            }
            div { class: "ui-actions",
                ActionButton { label: "Refresh Loadout", disabled: busy,
                    onclick: move |_| { if context.in_session(session) { refresh_scouts.call(()); context.load_agent(refresh_id.clone(), true); } } }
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
    let category_actions = match settings_data.category {
        Category::Models => Some(provider_sections.models_actions),
        Category::ToolApproval => {
            let forward = approval.on_intent;
            Some(rsx! {
                ToolApprovalRefresh { busy: approval.data.status.pending,
                    on_refresh: move |_| forward.call(ToolApprovalIntent::Reload) }
            })
        }
        _ => None,
    };
    let category_content = match settings_data.category {
        Category::Models => Some(provider_sections.models),
        Category::Connections => Some(provider_sections.connections),
        Category::ToolApproval => {
            let forward = approval.on_intent;
            // Intents are forwarded unguarded; a readonly role must regate them.
            debug_assert!(!settings_data.readonly());
            let show_authorization = approval.data.loaded;
            Some(rsx! {
                ToolApprovalView { data: approval.data, refresh_in_header: true, on_intent: move |intent| match intent {
                    ToolApprovalIntent::OpenProviders => on_settings.call(SettingsIntent::Navigate(Category::Models)),
                    intent => forward.call(intent),
                } }
                if show_authorization { crate::components::shell::authorization::AuthorizationSettings {} }
            })
        }
        Category::Skills => Some(
            rsx! { skills::InventoryActions { context, data: settings_data.clone(), session, on_intent: on_settings, on_editor_request: request_editor } },
        ),
        Category::Integrations => Some(
            rsx! { integrations::InventoryActions { context, data: settings_data.clone(), session, on_intent: on_settings, on_editor_request: request_editor } },
        ),
        Category::Files => Some(files),
        Category::Agents => Some(management.content),
        Category::Users => members,
        _ => personal.content,
    };
    if category_content.is_some() {
        settings_data.load = saturn_app_client::surfaces::settings::LoadState::Ready;
    }
    let editor = snapshot.editor.clone();
    let guard = snapshot.life.guard.clone();
    let pending = snapshot.life.any_pending();
    let section_guard = snapshot.section_guard.clone().and_then(|id| {
        section_coordinator
            .peek()
            .targets()
            .into_iter()
            .find(|target| target.id == id)
    });
    let slash_skills = selected.as_ref().and_then(|id| {
        snapshot
            .agents
            .get(id)
            .map(|draft| (id.clone(), draft.slash_skills()))
    });
    drop(snapshot);

    let overlays = rsx! {
        SettingsView { data: settings_data, category_content, category_actions, on_intent: on_settings, on_editor_request: request_editor,
            capabilities: SettingsCapabilities {
                categories: Some(data::live_settings_categories()),
                forms: Some(vec![FormId::Account, FormId::Provider, FormId::Tier, FormId::Model, FormId::Instructions]),
                controls: Some(personal_controls()), inventory_create: false,
                inventory_associations: true, role_badge: false,
                tier_metadata: false, tier_fallback: false, ..Default::default()
            }
        }
        {provider_sections.overlays}
        {precreate.overlays}
        {management.overlays}
        integrations::Confirmation { context, session }
        skills::ForkDialog { context, session }
        if let Some(target) = section_guard {
            DialogFrame { id: "production-settings-close", title: "Unapplied changes", class: "loadout-dialog",
                on_close: move |_| { if context.in_session(session) { context.keep_editing(); } },
                p { "{target.label}: keep editing, or discard this target only." }
                if target.pending { p { role: "status", "An operation is pending. Wait for it to finish." } }
                if let Some(error) = &target.error { p { class: "ui-error", "{error}" } }
                div { class: "ui-actions",
                    ActionButton { label: "Keep editing", onclick: move |_| { if context.in_session(session) { context.keep_editing(); } } }
                    ActionButton { label: "Discard and continue", tone: ButtonTone::Danger, disabled: !target.can_discard(),
                        onclick: { let id = target.id.clone(); move |_| { if context.in_session(session) { context.discard_section(id.clone()); } } } }
                }
            }
        }
        if let Some(model) = editor {
            SharedEditor { model: model.clone(), allow_agent_variant: false,
                allow_supporting_file_edit: false, allow_response_settings: true, allow_credential_management: false,
                allow_http_test: model.request.kind == EditorKind::Http,
                http_auth_kinds: Some(if model.mode == CommitMode::Create {vec!["none", "bearer", "bot", "api_key", "basic"]} else {vec!["none", "bearer", "bot", "api_key", "basic", "url_inline"]}.into_iter().map(str::to_string).collect()),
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
        agent_picker: agent_picker::view(context, models, tiers, model_picker_ready, model_writes),
        slash_skills,
        loadout,
        overlays,
        loadout_open,
        reduced_motion,
        on_shell_intent,
        resolve_create: precreate.resolve_create,
        on_create_committed: precreate.on_create_committed,
        on_management: management.on_intent,
        request_navigation: use_callback(move |intent| context.request_navigation(intent)),
    }
}

fn personal_controls() -> Vec<saturn_app_client::surfaces::settings::ControlDestination> {
    use saturn_app_client::surfaces::settings::{ControlDestination, CONTROLS};
    const SHOWN: [&str; 16] = [
        "display-name",
        "identity",
        "bindings",
        "provider",
        "tier",
        "context",
        "guidance",
        "search",
        "github",
        "hosts",
        "tool-approval",
        "execution",
        "backup",
        "diagnostics",
        "files",
        "agent-management",
    ];
    let mut controls: Vec<_> = CONTROLS
        .iter()
        .filter(|control| SHOWN.contains(&control.id))
        .map(|&control| ControlDestination {
            keywords: match control.id {
                "diagnostics" if crate::render_health::desktop::active() => {
                    "browser connection rtk estimate copy diagnostics"
                }
                "context" => "tokens compaction limits",
                "tier" => "model effort default",
                "execution" => "pause resume concurrency cap pending",
                _ => control.keywords,
            },
            ..control
        })
        .collect();
    controls.extend([
        ControlDestination {
            category: Category::Runtime,
            id: "scout-models",
            label: "Scout models",
            keywords: "skill tool approval identical chat global",
        },
        ControlDestination {
            category: Category::Runtime,
            id: "scouts",
            label: "Scout review intervals",
            keywords: "skill tool turns activation frequency",
        },
        ControlDestination {
            category: Category::General,
            id: "display",
            label: "Conversation display",
            keywords: "font size history batch",
        },
        ControlDestination {
            category: Category::General,
            id: "streaming",
            label: "Streaming",
            keywords: "typewriter rate drain speed",
        },
    ]);
    controls
}

fn agent_selection(
    ui: Signal<UiState>,
    state: Signal<ConfigurationState>,
) -> Memo<(Option<String>, Option<String>, u64)> {
    use_memo(move || {
        (
            ui.read().selected_node.clone(),
            state.read().user.clone(),
            state.read().life.session,
        )
    })
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static UI: RefCell<Option<Signal<UiState>>> = const { RefCell::new(None) };
        static REFRESHES: Cell<usize> = const { Cell::new(0) };
    }

    fn root() -> Element {
        let ui = use_signal(|| UiState {
            selected_node: Some("a".into()),
            ..Default::default()
        });
        let state = use_signal(|| ConfigurationState {
            user: Some("u".into()),
            ..Default::default()
        });
        UI.with(|slot| *slot.borrow_mut() = Some(ui));
        let selected = agent_selection(ui, state);
        use_effect(move || {
            let _ = selected();
            REFRESHES.with(|count| count.set(count.get() + 1));
        });
        rsx! {}
    }

    #[test]
    fn preferences_do_not_schedule_agent_refresh_but_selection_does() {
        REFRESHES.with(|count| count.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(REFRESHES.with(Cell::get), 1);
        dom.in_runtime(|| {
            let mut ui = UI.with(|slot| slot.borrow().unwrap());
            ui.write().typewriter_rate_cps += 1.0;
            ui.write().agent_panel_font_scale += 0.1;
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(REFRESHES.with(Cell::get), 1);
        dom.in_runtime(|| {
            UI.with(|slot| slot.borrow().unwrap()).write().selected_node = Some("b".into());
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(REFRESHES.with(Cell::get), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::personal_controls;
    use saturn_app_client::surfaces::settings::CONTROLS;

    #[test]
    fn personal_controls_filter_and_override_search_keywords() {
        let controls = personal_controls();
        let ids: Vec<_> = controls.iter().map(|control| control.id).collect();
        assert_eq!(
            ids,
            [
                "files",
                "agent-management",
                "display-name",
                "identity",
                "bindings",
                "provider",
                "tier",
                "context",
                "guidance",
                "search",
                "github",
                "hosts",
                "tool-approval",
                "execution",
                "backup",
                "diagnostics",
                "scout-models",
                "scouts",
                "display",
                "streaming",
            ]
        );
        let keywords = |id| {
            controls
                .iter()
                .find(|control| control.id == id)
                .unwrap()
                .keywords
        };
        assert_eq!(keywords("context"), "tokens compaction limits");
        assert_eq!(keywords("tier"), "model effort default");
        assert_eq!(
            keywords("execution"),
            "pause resume concurrency cap pending"
        );
        let diagnostics = CONTROLS.iter().find(|c| c.id == "diagnostics").unwrap();
        assert_eq!(keywords("diagnostics"), diagnostics.keywords);
    }
}
