use dioxus::prelude::*;
use saturn_app_client::surfaces::{
    conversation::*, loadout::*, settings::*, shell::*, EditorRequest,
};
use saturn_app_client::ui::ActionButton;
use std::collections::BTreeMap;

use saturn_app_client::surfaces::conversation::preview::{
    copy_fixture_message, ClipboardFixture, ConversationFixture,
};
use saturn_app_client::surfaces::loadout::preview::{
    fixture_loadout, EditorSession, LoadoutFixture,
};
use saturn_app_client::surfaces::settings::preview::SettingsFixture;
use saturn_app_client::surfaces::shell::preview::{FirstSendResult, StartFixture};

struct ComposedFixture {
    navigation: NavigationModel,
    sidebar: SidebarState,
    start: StartFixture,
    chats: BTreeMap<String, ConversationFixture>,
    new_chat: ConversationFixture,
    loadout: LoadoutFixture,
    loadout_open: bool,
    menu_open: bool,
    handoff: Option<String>,
    attachment: Option<AttachmentDisplay>,
    settings: SettingsFixture,
    editor_request: Option<EditorRequest>,
    result: FirstSendResult,
}

impl ComposedFixture {
    fn chat(agent: &str, name: &str, scenario: &str) -> ConversationFixture {
        let mut chat = ConversationFixture::new(scenario);
        chat.conversation.id = format!("composed-history-{agent}");
        chat.conversation.agent_name = name.into();
        chat.composer.id = "composed-composer".into();
        chat.composer.agent_working = false;
        chat
    }

    fn new() -> Self {
        let agents: Vec<_> = [("atlas-fixture", "Atlas"), ("lyra-fixture", "Lyra")]
            .into_iter()
            .map(|(id, name)| AgentRow {
                avatar_src: None,
                id: id.into(),
                name: name.into(),
                role: "Fixture agent".into(),
                initial: name[..1].into(),
                depth: 0,
                shape: AvatarShape::Circle,
                status: AgentStatus::Idle,
                stale: false,
                favorite: id == "atlas-fixture",
            })
            .collect();
        Self {
            navigation: NavigationModel {
                user_name: "Alice".into(),
                agents,
                needs_you: vec![NeedsYouRow {
                    agent_id: "atlas-fixture".into(),
                    agent_name: "Atlas".into(),
                    pending_requests: 2,
                    oldest_request_id: "request-1".into(),
                    safe_preview: "Choose a layout".into(),
                }],
                needs_open: true,
                favorites_open: true,
                swarm_open: true,
                ..Default::default()
            },
            sidebar: SidebarState::default(),
            start: StartFixture::default(),
            chats: BTreeMap::from([
                (
                    "atlas-fixture".into(),
                    Self::chat("atlas-fixture", "Atlas", "Requests"),
                ),
                (
                    "lyra-fixture".into(),
                    Self::chat("lyra-fixture", "Lyra", "Empty"),
                ),
            ]),
            new_chat: Self::chat("new", "New agent", "Empty"),
            loadout: LoadoutFixture::new(),
            loadout_open: false,
            menu_open: false,
            handoff: None,
            attachment: None,
            settings: SettingsFixture::default(),
            editor_request: None,
            result: FirstSendResult::Success,
        }
    }

    fn current_chat(&self) -> &ConversationFixture {
        self.navigation
            .selected_agent
            .as_ref()
            .and_then(|id| self.chats.get(id))
            .unwrap_or(&self.new_chat)
    }

    fn current_chat_mut(&mut self) -> &mut ConversationFixture {
        if let Some(id) = &self.navigation.selected_agent {
            self.chats.get_mut(id).expect("selected fixture agent")
        } else {
            &mut self.new_chat
        }
    }

    fn select(&mut self, id: String) {
        if self.chats.contains_key(&id) {
            self.attachment = None;
            self.navigation.selected_agent = Some(id.clone());
            self.loadout.selected = id;
            self.navigation.launcher_open = false;
            self.start.phase = StartPhase::Chat;
            self.start.operation = StartOperation::Ready;
            self.menu_open = false;
        }
    }

    fn shell_intent(&mut self, intent: ShellIntent) {
        match intent {
            ShellIntent::NewChat => {
                self.attachment = None;
                self.navigation.selected_agent = None;
                self.start.enter_new_chat();
                self.loadout_open = false;
            }
            ShellIntent::SelectAgent(id) => self.select(id),
            ShellIntent::OpenRequest {
                agent_id,
                request_id,
            } => {
                self.select(agent_id);
                self.conversation_intent(ConversationIntent::RestoreRequest(request_id));
            }
            ShellIntent::ToggleSidebar => self.sidebar.collapsed = !self.sidebar.collapsed,
            ShellIntent::SidebarChanged(state) => self.sidebar = state,
            ShellIntent::ToggleNeeds => self.navigation.needs_open = !self.navigation.needs_open,
            ShellIntent::ToggleFavorites => {
                self.navigation.favorites_open = !self.navigation.favorites_open
            }
            ShellIntent::ToggleSwarm => self.navigation.swarm_open = !self.navigation.swarm_open,
            ShellIntent::ToggleLauncher => {
                self.navigation.launcher_open = !self.navigation.launcher_open
            }
            ShellIntent::OpenAgentMenu { agent_id, x, y } => {
                self.navigation.agent_menu = self
                    .navigation
                    .agents
                    .iter()
                    .find(|agent| agent.id == agent_id)
                    .cloned()
                    .map(|agent| AgentMenuModel {
                        header: HeaderModel {
                            agent,
                            capabilities: AgentCapabilities {
                                loadout: true,
                                favorite: true,
                                ..Default::default()
                            },
                            menu_open: false,
                            busy: false,
                            error: None,
                        },
                        x,
                        y,
                    });
            }
            ShellIntent::CloseAgentMenu => self.navigation.agent_menu = None,
            ShellIntent::ToggleAgentMenu => self.menu_open = !self.menu_open,
            ShellIntent::LauncherQuery(query) => self.navigation.launcher_query = query,
            ShellIntent::CloseLoadout => self.loadout_open = false,
            ShellIntent::AgentAction {
                action: AgentAction::Loadout,
                ..
            } => self.loadout_open = true,
            ShellIntent::AgentAction {
                agent_id,
                action: AgentAction::ToggleFavorite,
            } => {
                if let Some(agent) = self.navigation.agents.iter_mut().find(|a| a.id == agent_id) {
                    agent.favorite = !agent.favorite;
                }
            }
            ShellIntent::Settings => self.settings.dispatch(SettingsIntent::Open),
            ShellIntent::CreateAgent => self.handoff = Some(
                "Create agent intent · existing placement flow belongs to the application adapter"
                    .into(),
            ),
            _ => {}
        }
    }

    fn composer_intent(&mut self, intent: ComposerIntent) -> bool {
        if let ComposerIntent::PreviewAttachment(id) = &intent {
            self.attachment = self
                .current_chat()
                .composer
                .attachments
                .iter()
                .find(|file| &file.id == id)
                .cloned();
        }
        if self.navigation.selected_agent.is_none()
            && self.new_chat.composer.phase == ComposerPhase::WaitingUploads
            && matches!(intent, ComposerIntent::RemoveAttachment(_))
        {
            self.new_chat.composer.phase = ComposerPhase::Ready;
            self.new_chat.composer_intent(intent);
            if self
                .new_chat
                .composer
                .attachments
                .iter()
                .all(|a| a.state == AttachmentState::Ready)
            {
                return self.composer_intent(ComposerIntent::Submit);
            }
            self.new_chat.composer.phase = ComposerPhase::WaitingUploads;
            return false;
        }
        if matches!(intent, ComposerIntent::Submit) && self.navigation.selected_agent.is_none() {
            let display = self.new_chat.composer.clone();
            if !display.can_submit() {
                return false;
            }
            // Upload-wait belongs to the existing conversation fixture reducer.
            if display
                .attachments
                .iter()
                .any(|a| a.state != AttachmentState::Ready)
            {
                self.new_chat.composer_intent(intent);
                return false;
            }
            if self.result == FirstSendResult::CreateFailure {
                self.start.operation = StartOperation::CreateFailed;
                return false;
            }
            self.start.creates += 1;
            let id = format!("fixture-created-{}", self.start.creates);
            self.start.created_agent = Some(id.clone());
            self.start.phase = StartPhase::Transitioning;
            self.start.operation = if self.result == FirstSendResult::SendFailure {
                StartOperation::SendFailed
            } else {
                StartOperation::Ready
            };
            let name = format!("New agent {}", self.start.creates);
            let mut chat = self.new_chat.clone();
            chat.conversation.id = format!("composed-history-{id}");
            chat.conversation.agent_name = name.clone();
            chat.set_submission_failure(self.result == FirstSendResult::SendFailure);
            chat.composer_intent(intent);
            chat.set_submission_failure(false);
            self.chats.insert(id.clone(), chat);
            let mut model = fixture_loadout(&id);
            model.name = name.clone();
            self.loadout.agents.insert(id.clone(), model);
            self.loadout.selected = id.clone();
            self.navigation.agents.push(AgentRow {
                avatar_src: None,
                id: id.clone(),
                name,
                role: String::new(),
                initial: "N".into(),
                depth: 0,
                shape: AvatarShape::Circle,
                status: AgentStatus::Idle,
                stale: false,
                favorite: false,
            });
            self.navigation.selected_agent = Some(id);
            self.new_chat = Self::chat("new", "New agent", "Empty");
            true
        } else {
            if matches!(intent, ComposerIntent::Submit) && self.current_chat().composer.can_submit()
            {
                self.start.operation = StartOperation::Ready;
            }
            self.current_chat_mut().composer_intent(intent);
            false
        }
    }

    fn complete_uploads(&mut self) -> bool {
        let chat = self.current_chat_mut();
        for file in &mut chat.composer.attachments {
            file.state = AttachmentState::Ready;
        }
        if chat.composer.phase != ComposerPhase::WaitingUploads {
            return false;
        }
        if self.navigation.selected_agent.is_none() {
            self.new_chat.composer.phase = ComposerPhase::Ready;
            self.composer_intent(ComposerIntent::Submit)
        } else {
            self.current_chat_mut().submit_waiting_if_ready();
            false
        }
    }

    fn conversation_intent(&mut self, intent: ConversationIntent) {
        match &intent {
            ConversationIntent::PreviewAttachment(id) => {
                self.attachment =
                    self.current_chat()
                        .conversation
                        .entries
                        .iter()
                        .find_map(|entry| match entry {
                            TranscriptEntry::Human(message) => message
                                .attachments
                                .iter()
                                .find(|file| &file.id == id)
                                .cloned(),
                            _ => None,
                        });
            }
            ConversationIntent::OpenProtectedRequest(_) => self.handoff = Some(
                "Protected credential flow · no credential is collected or stored in this fixture"
                    .into(),
            ),
            ConversationIntent::DownloadAttachment(id) => {
                self.handoff = Some(format!(
                    "Download intent for {id} · fixture file has no remote download"
                ))
            }
            _ => {}
        }
        self.current_chat_mut().conversation_intent(intent);
        self.refresh_requests();
    }

    fn refresh_requests(&mut self) {
        self.navigation.needs_you = self
            .navigation
            .agents
            .iter()
            .filter_map(|agent| {
                let chat = self.chats.get(&agent.id)?;
                let pending: Vec<_> = chat
                    .conversation
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        TranscriptEntry::Request(request)
                            if request.eligible
                                && !matches!(request.state, RequestState::Resolved { .. }) =>
                        {
                            Some(request)
                        }
                        _ => None,
                    })
                    .collect();
                let oldest = pending.first()?;
                let safe_preview = match &oldest.content {
                    RequestContent::Questions(questions) => questions
                        .first()
                        .map(|q| q.prompt.clone())
                        .unwrap_or_default(),
                    RequestContent::Protected { label } => label.clone(),
                    RequestContent::ToolApproval { .. } => "Tool approval".into(),
                };
                Some(NeedsYouRow {
                    agent_id: agent.id.clone(),
                    agent_name: agent.name.clone(),
                    pending_requests: pending.len(),
                    oldest_request_id: oldest.id.clone(),
                    safe_preview,
                })
            })
            .collect();
    }

    fn loadout_intent(&mut self, intent: LoadoutIntent) {
        self.loadout.intent(intent, "success");
        if let Some(model) = self.loadout.agents.get(&self.loadout.selected) {
            if let Some(agent) = self
                .navigation
                .agents
                .iter_mut()
                .find(|agent| agent.id == model.agent_id)
            {
                agent.name = model.name.clone();
                agent.role = model.role.clone();
                agent.initial = model.name.chars().take(1).collect();
            }
            if let Some(chat) = self.chats.get_mut(&model.agent_id) {
                chat.conversation.agent_name = model.name.clone();
            }
        }
    }

    fn settings_intent(&mut self, intent: SettingsIntent) {
        self.settings.dispatch(intent);
        self.take_editor_request();
    }

    fn take_editor_request(&mut self) {
        if !self.settings.data.open {
            if let Some(request) = self.settings.editor_request.take() {
                self.editor_request = Some(request);
            }
        }
    }
}

fn push_history(agent: Option<&str>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window() {
        let hash = agent.map_or_else(
            || "#fixture/new".to_string(),
            |id| format!("#fixture/chat/{id}"),
        );
        if window.location().hash().ok().as_deref() != Some(hash.as_str()) {
            if let Ok(history) = window.history() {
                let _ = history.push_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&hash));
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = agent;
}

fn reveal_request(id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(element) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(id))
        {
            element.scroll_into_view();
            if let Some(element) = element.dyn_ref::<web_sys::HtmlElement>() {
                let _ = element.focus();
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

#[cfg(target_arch = "wasm32")]
type PopStateCallback = (
    web_sys::Window,
    wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
);

#[derive(Default)]
struct HistoryListener {
    #[cfg(target_arch = "wasm32")]
    listener: Option<PopStateCallback>,
}
impl HistoryListener {
    fn install(mut fixture: Signal<ComposedFixture>, mut generation: Signal<u64>) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            let Some(window) = web_sys::window() else {
                return Self::default();
            };
            let target = window.clone();
            let mut apply = move || {
                let hash = target.location().hash().unwrap_or_default();
                let mut state = fixture.write();
                if let Some(id) = hash.strip_prefix("#fixture/chat/") {
                    state.select(id.into());
                } else {
                    state.shell_intent(ShellIntent::NewChat);
                }
                generation.set(generation() + 1);
            };
            apply();
            let listener = wasm_bindgen::closure::Closure::wrap(Box::new(
                move |_: web_sys::Event| apply(),
            ) as Box<dyn FnMut(_)>);
            let _ = window
                .add_event_listener_with_callback("popstate", listener.as_ref().unchecked_ref());
            Self {
                listener: Some((window, listener)),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (&mut fixture, &mut generation);
            Self::default()
        }
    }
}
impl Drop for HistoryListener {
    fn drop(&mut self) {
        #[cfg(target_arch = "wasm32")]
        if let Some((window, listener)) = &self.listener {
            use wasm_bindgen::JsCast;
            let _ = window
                .remove_event_listener_with_callback("popstate", listener.as_ref().unchecked_ref());
        }
    }
}

fn system_reduced_motion() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(window) = web_sys::window() else {
            return false;
        };
        js_sys::Reflect::get(&window, &"matchMedia".into())
            .ok()
            .and_then(|function| function.dyn_into::<js_sys::Function>().ok())
            .and_then(|function| {
                function
                    .call1(&window, &"(prefers-reduced-motion: reduce)".into())
                    .ok()
            })
            .and_then(|query| js_sys::Reflect::get(&query, &"matches".into()).ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }
    #[cfg(not(target_arch = "wasm32"))]
    false
}

fn settle_transition(mut fixture: Signal<ComposedFixture>, mut generation: Signal<u64>) {
    push_history(fixture.read().navigation.selected_agent.as_deref());
    let token = generation() + 1;
    generation.set(token);
    if fixture.read().settings.data.reduce_motion || system_reduced_motion() {
        fixture.write().start.phase = StartPhase::Chat;
        return;
    }
    spawn(async move {
        gloo_timers::future::TimeoutFuture::new(700).await;
        if generation() == token {
            fixture.write().start.phase = StartPhase::Chat;
        }
    });
}

#[component]
pub(super) fn ComposedPreview() -> Element {
    let mut fixture = use_signal(ComposedFixture::new);
    let clipboard = use_signal(ClipboardFixture::default);
    let mut generation = use_signal(|| 0_u64);
    let _history =
        use_hook(move || std::rc::Rc::new(HistoryListener::install(fixture, generation)));
    let (
        navigation,
        sidebar,
        phase,
        operation,
        loadout_open,
        reduced,
        chat,
        loadout,
        settings,
        editor,
    ) = {
        let data = fixture.read();
        let loadout = data.loadout.agents.get(&data.loadout.selected).cloned();
        (
            data.navigation.clone(),
            data.sidebar,
            data.start.phase,
            data.start.operation,
            data.loadout_open,
            data.settings.data.reduce_motion || system_reduced_motion(),
            data.current_chat().clone(),
            loadout,
            data.settings.data.clone(),
            data.editor_request
                .clone()
                .or_else(|| data.loadout.editor.clone()),
        )
    };
    let header = navigation
        .selected_agent
        .as_ref()
        .and_then(|id| navigation.agents.iter().find(|a| &a.id == id))
        .cloned()
        .map(|agent| HeaderModel {
            agent,
            capabilities: AgentCapabilities {
                loadout: true,
                favorite: true,
                ..Default::default()
            },
            menu_open: fixture.read().menu_open,
            busy: false,
            error: None,
        });
    let planet_motion = APPROVED_PLANET_MOTION.to_string();
    let planet_still = APPROVED_PLANET_STILL.to_string();
    let composer_focus_id = format!("{}-text", chat.composer.id);
    let request_tab = rsx! { MinimizedRequestTab {
        conversation_id: chat.conversation.id.clone(), requests: chat.conversation.minimized_requests(),
        on_intent: move |intent| fixture.write().conversation_intent(intent),
    } };
    rsx! {
        div { class: "ui-composed-preview",
            div { class: "ui-composed-controls", aria_label: "Composed fixture controls",
                span { "Local fixtures · no runtime or saved data" }
                if let Some(handoff) = &fixture.read().handoff { span { role: "status", "{handoff}" } }
                label { r#for: "composed-result", "First send" }
                select { id: "composed-result", class: "ui-select",
                    onchange: move |event| fixture.write().result = match event.value().as_str() {
                        "create-fail" => FirstSendResult::CreateFailure,
                        "send-fail" => FirstSendResult::SendFailure, _ => FirstSendResult::Success,
                    },
                    option { value: "success", "Success" }
                    option { value: "create-fail", "Create fails" }
                    option { value: "send-fail", "Send fails" }
                }
                ActionButton { label: "Complete fixture uploads", onclick: move |_| {
                    let transitioned = fixture.write().complete_uploads();
                    if transitioned { settle_transition(fixture, generation); }
                } }
                ActionButton { label: "Reset composition", onclick: move |_| { fixture.set(ComposedFixture::new()); generation.set(generation() + 1); } }
            }
            ShellFrame {
                id: "composed-shell", navigation, sidebar, phase, operation, header,
                planet_src: planet_motion, planet_still_src: planet_still,
                loadout_open, reduced_motion: reduced,
                on_intent: move |intent| {
                    if matches!(intent, ShellIntent::NewChat | ShellIntent::SelectAgent(_) | ShellIntent::OpenRequest { .. }) {
                        generation.set(generation() + 1);
                    }
                    let request = if let ShellIntent::OpenRequest { request_id, .. } = &intent { Some(request_id.clone()) } else { None };
                    let is_navigation = matches!(intent, ShellIntent::NewChat | ShellIntent::SelectAgent(_) | ShellIntent::OpenRequest { .. });
                    fixture.write().shell_intent(intent);
                    if is_navigation { push_history(fixture.read().navigation.selected_agent.as_deref()); }
                    if let Some(request) = request {
                        let token = generation();
                        spawn(async move {
                            gloo_timers::future::TimeoutFuture::new(0).await;
                            if generation() == token { reveal_request(&request); }
                        });
                    }
                },
                conversation: rsx! {
                    Conversation { display: chat.conversation, composer_focus_id: Some(composer_focus_id), fill_parent: true,
                        copy_feedback: clipboard.read().feedback.clone(), on_copy: move |request| copy_fixture_message(clipboard, request),
                        on_intent: move |intent| fixture.write().conversation_intent(intent) }
                },
                composer: rsx! {
                    Composer { display: chat.composer, request_tab: Some(request_tab),
                        placeholder: if phase == StartPhase::Start { "What will you accomplish next?" } else { "Message…" },
                        on_intent: move |intent| {
                            let transitioned = fixture.write().composer_intent(intent);
                            if transitioned { settle_transition(fixture, generation); }
                        },
                        on_attachments: move |selection| fixture.write().current_chat_mut().select_attachments(selection),
                    }
                },
                loadout: rsx! {
                    if let Some(model) = loadout {
                        LoadoutView { model, show_heading: false, on_intent: move |intent| fixture.write().loadout_intent(intent) }
                    }
                },
            }
            if let Some(attachment) = fixture.read().attachment.clone() {
                AttachmentPreview { id: "composed-attachment-preview", attachment,
                    on_close: move |_| fixture.write().attachment = None }
            }
            SettingsView { data: settings,
                on_intent: move |intent| fixture.write().settings_intent(intent),
                on_editor_request: move |request| {
                    let mut data = fixture.write(); data.settings.open_editor(request); data.take_editor_request();
                },
            }
            if let Some(request) = editor {
                EditorSession { key: "{request.kind:?}-{request.item_id}-{request.agent_id:?}",
                    initial_model: fixture.read().loadout.editor_model(&request), outcome: "success",
                    on_applied: move |model| fixture.write().loadout.save_editor(model),
                    on_closed: move |_| { let mut data = fixture.write(); data.editor_request = None; data.loadout.editor = None; },
                }
            }
        }
    }
}

#[component]
pub(super) fn SettingsWithEditor() -> Element {
    let mut request = use_signal(|| None::<EditorRequest>);
    let mut definitions = use_signal(LoadoutFixture::new);
    rsx! {
        saturn_app_client::surfaces::settings::preview::SettingsPreview {
            on_editor_request: move |next| request.set(Some(next)),
        }
        if let Some(current) = request() {
            EditorSession { key: "{current.kind:?}-{current.item_id}-{current.agent_id:?}",
                initial_model: definitions.read().editor_model(&current), outcome: "success",
                on_applied: move |model| definitions.write().save_editor(model),
                on_closed: move |_| request.set(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_requests_advance_to_oldest_eligible_destination() {
        let mut data = ComposedFixture::new();
        data.select("atlas-fixture".into());
        if let TranscriptEntry::Request(request) = data.current_chat_mut().conversation.entries.iter_mut().find(|entry| matches!(entry, TranscriptEntry::Request(request) if request.id == "request-1")).unwrap() {
            request.state = RequestState::Resolved { answered_by: "Alice".into(), answers: vec![] };
        }
        data.refresh_requests();
        assert_eq!(data.navigation.needs_you[0].pending_requests, 1);
        assert_eq!(
            data.navigation.needs_you[0].oldest_request_id,
            "credential-1"
        );
        if let Some(TranscriptEntry::Request(request)) =
            data.current_chat_mut().conversation.entries.last_mut()
        {
            request.eligible = false;
        }
        data.refresh_requests();
        assert!(data.navigation.needs_you.is_empty());
    }

    #[test]
    fn opening_new_chat_creates_nothing_and_failed_creation_keeps_the_draft() {
        let mut data = ComposedFixture::new();
        data.shell_intent(ShellIntent::NewChat);
        data.new_chat.composer.text = "Keep this message".into();
        data.result = FirstSendResult::CreateFailure;
        assert!(!data.composer_intent(ComposerIntent::Submit));
        assert_eq!(data.start.creates, 0);
        assert_eq!(data.current_chat().composer.text, "Keep this message");
        assert!(data.navigation.selected_agent.is_none());
    }

    #[test]
    fn failed_first_submission_keeps_agent_but_not_a_replay_draft() {
        let mut data = ComposedFixture::new();
        data.new_chat.composer.text = "A failed fixture message".into();
        data.result = FirstSendResult::SendFailure;
        assert!(data.composer_intent(ComposerIntent::Submit));
        assert_eq!(data.start.creates, 1);
        assert!(data.current_chat().composer.text.is_empty());
        assert!(matches!(
            data.current_chat().conversation.entries[0],
            TranscriptEntry::FailedSend { .. }
        ));
        assert!(!data.composer_intent(ComposerIntent::Submit));
        assert_eq!(data.start.creates, 1);
    }

    fn uploading_file() -> AttachmentDisplay {
        AttachmentDisplay {
            id: "pending".into(),
            name: "notes.txt".into(),
            detail: "Local fixture".into(),
            state: AttachmentState::Uploading { percent: Some(20) },
            image_src: None,
        }
    }

    #[test]
    fn first_send_waits_for_uploads_then_creates_and_submits_only_once() {
        let mut data = ComposedFixture::new();
        data.new_chat.composer.attachments.push(uploading_file());
        assert!(!data.composer_intent(ComposerIntent::Submit));
        assert_eq!(data.start.creates, 0);
        assert!(data.complete_uploads());
        assert_eq!(data.start.creates, 1);
        assert_eq!(data.current_chat().conversation.entries.len(), 1);
        assert!(!data.complete_uploads());
        assert_eq!(data.start.creates, 1);
    }

    #[test]
    fn removing_last_upload_never_posts_before_creating_an_agent() {
        let mut data = ComposedFixture::new();
        data.new_chat.composer.text = "Text without the attachment".into();
        data.new_chat.composer.attachments.push(uploading_file());
        assert!(!data.composer_intent(ComposerIntent::Submit));
        assert!(data.composer_intent(ComposerIntent::RemoveAttachment("pending".into())));
        assert_eq!(data.start.creates, 1);
        assert_eq!(data.current_chat().conversation.entries.len(), 1);
    }

    #[test]
    fn loadout_close_and_agent_navigation_keep_separate_instruction_drafts() {
        let mut data = ComposedFixture::new();
        data.select("atlas-fixture".into());
        data.loadout
            .intent(LoadoutIntent::Instructions("Atlas draft".into()), "success");
        data.shell_intent(ShellIntent::CloseLoadout);
        data.select("lyra-fixture".into());
        assert_ne!(
            data.loadout.agents["lyra-fixture"].instructions,
            "Atlas draft"
        );
        data.select("atlas-fixture".into());
        assert_eq!(
            data.loadout.agents["atlas-fixture"].instructions,
            "Atlas draft"
        );
    }
}
