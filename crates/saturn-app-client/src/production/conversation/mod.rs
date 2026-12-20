//! Production conversation adapter inside the existing authenticated App tree.
mod accepted;
mod actions;
mod answers;
mod asks;
mod clipboard;
mod compacted;
mod controls;
mod detail;
mod dispatch;
mod echo;
mod files;
mod flow;
mod handoff;
mod history;
pub(super) mod model_pick;
mod projection;
mod queue;
mod reconciliation;
mod selection_focus;
mod timeline;
mod typing;
// Shared pure marker resolver; neither caller mounts the other's controller.
use crate::helpers::message_markers as markers;

use super::contract::{
    ConversationAdapter, CreateCommitted, CreateControls, CreateOptions, CreateTarget,
};
use crate::components::shell::tool_approval::use_tool_approvals;
use crate::models::{
    AgentStatus, AskUserState, CurrentUserState, DraftsState, GraphState, ModelsState,
    ProviderKeysState, StreamingState, TierModelsState, ToastKind, ToastState, UiState,
    UploadStatus,
};
use actions::{Actions, UploadFiles};
use answers::{AnswerState, Answers, AnswersProps, SecureForm};
use dioxus::prelude::*;
use flow::{Flow, Operation};
use saturn_app_client::surfaces::conversation::*;
use saturn_app_client::surfaces::shell::{AgentAction, ShellIntent, StartOperation, StartPhase};
use saturn_app_client::ui::ActionButton;

const PLACEMENT_NOTICE: &str = "Canvas agent placement is not available in this opt-in shell yet. No agent was created. Use the legacy canvas to place an agent; New chat is separate.";

pub(super) fn use_conversation(
    create_resolver: Signal<Callback<CreateTarget, Option<CreateOptions>>>,
    create_committed: Signal<EventHandler<CreateCommitted>>,
    file_navigation: Signal<EventHandler<ShellIntent>>,
    slash_skills: Signal<Option<(String, Vec<SlashCommand>)>>,
    model_writes: Signal<std::collections::HashSet<String>>,
) -> ConversationAdapter {
    let mut flow = use_signal(Flow::default);
    let mut accepted = use_signal(accepted::Accepted::default);
    let mut echoes = use_signal(echo::Echoes::default);
    let mut ui = use_context::<Signal<UiState>>();
    let mut drafts = use_context::<Signal<DraftsState>>();
    let graph = use_context::<Signal<GraphState>>();
    let user = use_context::<Signal<CurrentUserState>>();
    let mut uploads = use_signal(UploadFiles::new);
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let models = use_context::<Signal<ModelsState>>();
    let mut pending_questions = use_context::<Signal<AskUserState>>();
    let mut answer_state = use_signal(AnswerState::default);
    let mut navigation = use_signal(QuestionNavigation::default);
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut preview = use_signal(|| None::<AttachmentDisplay>);
    let streaming = use_context::<Signal<StreamingState>>();
    let mut clipboard = use_signal(clipboard::Clipboard::default);
    let tiers = use_context::<Signal<TierModelsState>>();
    let mut pick = use_signal(model_pick::Pick::load);
    let picked_create = use_callback(move |target: CreateTarget| {
        let options = create_resolver.peek().call(target)?;
        let current = model_pick::effective(&pick.peek(), &models.peek(), &tiers.peek());
        Some(model_pick::apply(options, &current))
    });
    let create_resolver = use_signal(|| picked_create);
    let identity = user.read().user.as_ref().map(|user| user.id.clone());
    // Synchronous admission closes the render→effect window for action callbacks.
    if flow.peek().session.user != identity || flow.peek().new_key.is_empty() {
        let previous = flow.peek().session.user.clone();
        flow.write().sync_user(identity);
        accepted.set(accepted::Accepted::default());
        echoes.set(echo::Echoes::default());
        answer_state.set(AnswerState::default());
        navigation.set(QuestionNavigation::default());
        preview.set(None);
        clipboard.write().reset();
        if previous.is_some() {
            let removed: Vec<_> = drafts
                .peek()
                .chat
                .values()
                .flat_map(|draft| draft.files.clone())
                .collect();
            actions::revoke(&removed);
            drafts.set(DraftsState::default());
            uploads.write().clear();
            ui.write().selected_node = None;
        }
    }
    let actions = Actions {
        flow,
        accepted,
        echoes,
        history: use_context(),
        inbox: use_context(),
        drafts,
        ui,
        graph,
        user,
        uploads,
        provider_keys,
        models,
        create_resolver,
        create_committed,
    };
    let answers = Answers {
        state: answer_state,
        pending: pending_questions,
        can_grant: use_context::<crate::net::github_grant::GithubGrantStatus>(),
        actions,
    };
    let request_composer_focus = selection_focus::use_selection_focus(actions);
    let mut asks = asks::use_asks(actions);
    let history = history::use_history(actions);
    let visible_stream = typing::use_typing(history.clone(), streaming);
    let shell_answers = answers;
    let on_shell_intent = use_callback(move |intent: ShellIntent| match intent {
        ShellIntent::NewChat => {
            ui.write().selected_node = None;
            focus_composer();
        }
        ShellIntent::CreateAgent => {
            // C/+ is deferred canvas placement, NOT the New chat orchestration.
            // Preserve selection/draft and truthfully expose the absent root seam.
            toasts.write().push(ToastKind::Info, PLACEMENT_NOTICE);
        }
        ShellIntent::SelectAgent(id) => {
            if graph.peek().nodes.contains_key(&id) {
                ui.write().selected_node = Some(id);
            }
        }
        ShellIntent::OpenRequest {
            agent_id,
            request_id,
        } => {
            if let Some(question) = shell_answers
                .questions()
                .iter()
                .find(|question| {
                    question.agent_id == agent_id && question.callback_id == request_id
                })
                .cloned()
            {
                if !projection::protected(&question) && !question.is_tool_approval() {
                    navigation
                        .write()
                        .select(format!("production-history-{agent_id}"), request_id.clone());
                }
                ui.write().selected_node = Some(agent_id);
                pending_questions.write().set_deferred(&request_id, false);
                if projection::protected(&question) {
                    shell_answers.open_secure(request_id);
                } else {
                    focus_request(&request_id);
                }
            }
        }
        ShellIntent::AgentAction {
            agent_id,
            action: AgentAction::Ask,
        } if graph
            .peek()
            .nodes
            .get(&agent_id)
            .is_some_and(|node| !node.id.starts_with("local-") && !node.is_ephemeral()) =>
        {
            ui.write().selected_node = Some(agent_id.clone());
            let text = drafts.peek().chat_text(&agent_id).to_owned();
            if ask_question(&text).is_none() {
                drafts
                    .write()
                    .set_chat_text(&agent_id, format!("/ask {text}"));
            }
            asks.state.write().errors.remove(&agent_id);
            focus_composer();
        }
        _ => {}
    });
    let controls = controls::use_controls(history.clone());
    let on_controls = controls.on_intent;
    let conv_answers = answers;
    let tool_approvals = use_tool_approvals();
    let mut conv_history = history.clone();
    let on_conversation = use_callback(move |intent: ConversationIntent| {
        match intent {
            ConversationIntent::OpenAsk(callback) => asks.open(&callback, false),
            ConversationIntent::ContinueAskHere(callback) => asks.open(&callback, true),
            ConversationIntent::ContinueAsk(callback) => asks.promote(callback),
            ConversationIntent::ToggleAsk(id) => asks.toggle(&id),
            ConversationIntent::AskFollowupDraft { exchange_id, text } => {
                asks.draft(exchange_id, text)
            }
            ConversationIntent::SubmitAskFollowup(id) => asks.follow_up(id),
            ConversationIntent::RefreshAsk(id) => asks.refresh(&id),
            ConversationIntent::OpenAskPromotion(id) => asks.open_promotion(id),
            ConversationIntent::NewAsk => {
                if let Some(target) = ui.peek().selected_node.clone() {
                    let text = drafts.peek().chat_text(&target).to_owned();
                    if ask_question(&text).is_none() {
                        drafts
                            .write()
                            .set_chat_text(&target, format!("/ask {text}"));
                    }
                    focus_composer();
                }
            }
            ConversationIntent::LoadOlder => conv_history.clone().older(),
            ConversationIntent::LoadOlderAsks => {
                if let Some(id) = ui.peek().selected_node.clone() {
                    asks.load_older(id);
                }
            }
            ConversationIntent::RetryHistory => {
                if conv_history.sync.enabled() {
                    conv_history.sync.retry();
                } else {
                    conv_history.retry += 1;
                }
            }
            ConversationIntent::JumpLatest => {
                conv_history.view.write().follow_latest();
            }
            ConversationIntent::ReadingPositionChanged {
                conversation_id,
                following,
            } => {
                let id = conv_history.view.peek().id.clone();
                if conversation_id == format!("production-history-{id}") {
                    conv_history.view.write().following.insert(id, following);
                    if following {
                        conv_history.view.write().unseen = 0;
                    }
                }
            }
            intent @ (ConversationIntent::BeginEdit(_)
            | ConversationIntent::ForkFrom(_)
            | ConversationIntent::ClearQueue
            | ConversationIntent::RemoveQueued(_)) => on_controls.call(intent),
            ConversationIntent::DismissFailedSend(id) => {
                if let Some(agent) = ui.peek().selected_node.as_deref() {
                    conv_history.dismiss_receipt(agent, &id);
                }
            }
            ConversationIntent::AnswerDraft {
                request_id,
                question,
                text,
            } => conv_answers.change(request_id, question, text),
            ConversationIntent::SubmitAnswer(id) => {
                conv_answers.submit(id, None);
            }
            ConversationIntent::DeclineRequest(id) => {
                conv_answers.decline(id);
            }
            ConversationIntent::DecideToolApproval {
                request_id,
                decision,
            } => {
                tool_approvals.decide(request_id, decision);
            }
            ConversationIntent::MinimizeRequest(id) => conv_answers.set_minimized(id, true),
            ConversationIntent::RestoreRequest(id) => conv_answers.set_minimized(id, false),
            ConversationIntent::OpenProtectedRequest(id) => {
                preview.set(None);
                conv_answers.open_secure(id);
            }
            ConversationIntent::PreviewAttachment(id) => {
                preview.set(find_attachment(&conv_history, &id));
            }
            ConversationIntent::DownloadAttachment(id) => {
                if let Some(path) = id.strip_prefix("file:") {
                    open_file(path);
                }
            }
            // Unsupported queue editing/send-now and destructive history rewrite are
            // never exposed. An injected intent has no effect.
            _ => {}
        }
    });
    let files = files::use_files(actions, history.clone(), on_conversation, file_navigation);
    let on_file_jump = files.on_jump;
    let on_shell_intent = use_callback(move |intent: ShellIntent| {
        if let ShellIntent::FilesGoToMessage {
            agent_id,
            filename,
            mime_type,
            created_at,
        } = intent
        {
            on_shell_intent.call(ShellIntent::SelectAgent(agent_id.clone()));
            on_file_jump.call(crate::models::FileRef {
                agent_id,
                filename,
                mime_type,
                created_at,
            });
        } else {
            on_shell_intent.call(intent);
        }
    });
    let composer_actions = actions;
    let history_follow = history.clone();
    let composer_key = actions.key();
    let on_composer = use_callback(move |intent: ComposerIntent| {
        let key = composer_actions.key();
        if key != composer_key {
            return;
        }
        match intent {
            ComposerIntent::SetHeight(height)
                if !flow.peek().busy(&key) && !flow.peek().waiting.contains(&key) =>
            {
                drafts.write().chat_mut(&key).manual_height = height
                    .filter(|height| height.is_finite())
                    .map(|height| height.clamp(24.0, 360.0));
            }
            ComposerIntent::DraftChanged(text) if !flow.peek().busy(&key) => {
                drafts.write().set_chat_text(&key, text);
            }
            ComposerIntent::SetPriority(priority)
                if !flow.peek().busy(&key) && !flow.peek().waiting.contains(&key) =>
            {
                drafts.write().chat_mut(&key).is_priority = priority;
            }
            ComposerIntent::Submit if !model_writes.peek().contains(&key) => {
                let source = drafts.peek().chat_text(&key).to_owned();
                if ask_question(&source).is_some() {
                    asks.submit(key, source);
                } else {
                    submit_and_follow(history_follow.view, || composer_actions.submit(key));
                }
            }
            ComposerIntent::CancelUploadWait => {
                flow.write().waiting.remove(&key);
            }
            ComposerIntent::Dismiss => {
                ui.write().selected_node = None;
            }
            ComposerIntent::RemoveAttachment(id) => {
                if let Some(local) = local_id(&id) {
                    composer_actions.remove_upload(&key, local);
                }
            }
            ComposerIntent::RetryUpload(id) => {
                if let Some(local) = local_id(&id) {
                    composer_actions.retry_upload(key, local);
                }
            }
            ComposerIntent::PreviewAttachment(id) => {
                preview.set(
                    drafts
                        .peek()
                        .chat
                        .get(&key)
                        .and_then(|draft| {
                            draft
                                .files
                                .iter()
                                .find(|file| Some(file.local_id) == local_id(&id))
                        })
                        .map(actions::draft_attachment),
                );
            }
            _ => {}
        }
    });
    let attachment_actions = actions;
    let attachment_key = actions.key();
    let on_attachments = use_callback(move |selection: AttachmentSelection| {
        let key = attachment_actions.key();
        if key != attachment_key {
            return;
        }
        match selection {
            AttachmentSelection::Files { files, .. } => {
                for file in files {
                    if let Some(file) = file.inner().downcast_ref::<web_sys::File>() {
                        attachment_actions.upload(key.clone(), file.clone());
                    }
                }
            }
            AttachmentSelection::Paste(event) => {
                #[cfg(target_arch = "wasm32")]
                if let Some(files) = event
                    .downcast::<web_sys::Event>()
                    .and_then(|event| {
                        use wasm_bindgen::JsCast;
                        event.dyn_ref::<web_sys::ClipboardEvent>()
                    })
                    .and_then(|event| event.clipboard_data())
                    .and_then(|data| data.files())
                {
                    if files.length() > 0 {
                        event.prevent_default();
                        for index in 0..files.length() {
                            if let Some(file) = files.get(index) {
                                attachment_actions.upload(key.clone(), file);
                            }
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                let _ = event;
            }
        }
    });
    // A cancelled wait does not cancel uploads. The captured owner's draft, not
    // the newly selected agent, is submitted after all uploads settle.
    use_effect(move || {
        let waiting = flow.read().waiting.clone();
        let snapshot = drafts.read();
        let ready: Vec<_> = waiting
            .into_iter()
            .filter(|key| {
                snapshot.chat.get(key).is_none_or(|draft| {
                    !draft
                        .files
                        .iter()
                        .any(|file| file.status == UploadStatus::Uploading)
                })
            })
            .collect();
        drop(snapshot);
        for key in ready {
            flow.write().waiting.remove(&key);
            actions.submit(key);
        }
    });
    let model_picker_ready = use_callback(move |id: String| {
        let flow = flow.peek();
        !flow.busy(&id) && !flow.busy(&format!("ask:{id}")) && !flow.waiting.contains(&id)
    });
    let key = actions.key();
    let selected = ui.read().selected_node.clone();
    let draft = drafts.read().chat.get(&key).cloned().unwrap_or_default();
    let operation = flow
        .read()
        .operations
        .get(&key)
        .copied()
        .unwrap_or_default();
    let chat_busy = flow.read().busy(&key);
    let busy = chat_busy || flow.read().busy(&format!("ask:{key}"));
    let waiting = flow.read().waiting.contains(&key);
    let agent_working = graph.read().nodes.get(&key).is_some_and(|node| {
        matches!(
            node.status,
            AgentStatus::Executing | AgentStatus::Reconnecting
        )
    });
    let readonly = selected.as_ref().is_some_and(|id| {
        graph.read().nodes.get(id).is_none_or(|node| {
            matches!(node.status, AgentStatus::Terminated) || node.id.starts_with("local-")
        })
    });
    // While the echo owns the outgoing snapshot, present a cleared composer;
    // the underlying draft stays locked until acceptance or a real failure.
    let echoed = chat_busy && draft.is_priority && operation == Operation::Sending;
    let display = ComposerDisplay {
        height_owner: format!("{}:{key}", flow.peek().session.revision),
        manual_height: draft.manual_height,
        id: "production-composer".into(),
        text: if echoed { String::new() } else { draft.text },
        attachments: if echoed {
            Vec::new()
        } else {
            draft.files.iter().map(actions::draft_attachment).collect()
        },
        phase: if echoed {
            ComposerPhase::Delivering
        } else if busy {
            ComposerPhase::Submitting
        } else if waiting {
            ComposerPhase::WaitingUploads
        } else {
            ComposerPhase::Ready
        },
        sync: if draft
            .files
            .iter()
            .any(|file| file.status == UploadStatus::Uploading)
        {
            DraftSync::LocalUploads
        } else {
            DraftSync::Synced
        },
        agent_working,
        priority: draft.is_priority,
        readonly,
    };
    let (conversation_display, older_asks) =
        history::use_display(history.clone(), asks, visible_stream);
    let integration_targets = use_memo(move || {
        let has_embeds = conversation_display
            .read()
            .entries
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::IntegrationEmbeds { .. }));
        if !has_embeds {
            return None;
        }
        ui.read().selected_node.clone()
    });
    let integration_lookup =
        crate::components::integrations::embeds::use_embed_lookup(integration_targets);
    let integration_embeds = use_callback(move |integration_ids: Vec<String>| {
        rsx! {
            crate::components::integrations::embeds::IntegrationEmbeds { integration_ids, lookup: integration_lookup }
        }
    });
    let mut conversation = conversation_display();
    conversation.working = agent_working;
    conversation.compacting = graph
        .read()
        .nodes
        .get(&key)
        .and_then(projection::compacting);
    if let Some(id) = &selected {
        conversation.entries.extend(answers.entries(id));
    }
    let needs_you = projection::needs_you(&answers.questions());
    let secure = answer_state.read().secure.clone().and_then(|id| {
        answers
            .questions()
            .into_iter()
            .find(|question| question.callback_id == id && projection::protected(question))
    });
    let ask_error = selected
        .as_ref()
        .and_then(|id| asks.state.read().errors.get(id).cloned());
    let agent_error = selected
        .as_ref()
        .and_then(|id| graph.read().nodes.get(id).and_then(projection::agent_error));
    let retry_target = selected.clone();
    let ask_available = selected.as_ref().is_some_and(|id| {
        graph
            .read()
            .nodes
            .get(id)
            .is_some_and(|node| !node.id.starts_with("local-") && !node.is_ephemeral())
    });
    let command_target = selected
        .as_ref()
        .and_then(|id| graph.read().nodes.get(id).map(|node| node.title.clone()));
    let commands = slash_skills
        .read()
        .as_ref()
        .filter(|(id, _)| Some(id) == selected.as_ref())
        .map(|(_, skills)| skills.clone())
        .unwrap_or_default();
    let error = flow.read().errors.get(&key).cloned();
    let inbox_error = history.view.read().inbox_error.clone();
    let removing = !history.view.read().removing.is_empty();
    let older_asks = older_asks();
    let older_failed = history.view.read().older_failed;
    let repair_failed = history.view.read().repair_failed;
    let repair = history.sync;
    let preview_display = preview.read().clone();
    let copy_feedback = clipboard.read().feedback.clone();
    let on_copy = use_callback(move |request| clipboard::copy(clipboard, request));
    let session_revision = flow.read().session.revision;
    let mut retry_history = history.clone();
    let create_key = actions.flow.read().new_key.clone();
    let picker = selected.is_none().then(|| {
        let disabled = busy || waiting || actions.flow.read().busy(&create_key);
        let (models, tiers) = (models.read(), tiers.read());
        let current = model_pick::effective(&pick.read(), &models, &tiers);
        model_pick::display(
            "production-model-picker",
            &current,
            &models,
            &tiers,
            disabled,
        )
    });
    let on_pick = use_callback(move |intent: ModelPickerIntent| {
        let new_key = flow.peek().new_key.clone();
        if flow.peek().busy(&new_key) {
            return;
        }
        let (models, tiers) = (models.peek(), tiers.peek());
        let current = model_pick::effective(&pick.peek(), &models, &tiers);
        let next = model_pick::choose(&current, intent, &models, &tiers);
        next.persist();
        pick.set(next);
    });
    let create_controls = CreateControls {
        target: selected
            .is_none()
            .then(|| actions.create_target())
            .flatten(),
        pending: actions.flow.read().busy(&create_key),
        error: actions.flow.read().errors.get(&create_key).cloned(),
        on_create_only: use_callback(move |target| actions.create_only(target)),
    };
    let submit_disabled = selected.is_some() && model_writes.read().contains(&key);
    let request_tab = rsx! { MinimizedRequestTab { conversation_id: conversation.id.clone(), requests: conversation.minimized_requests(), on_intent: on_conversation } };
    ConversationAdapter {
        model_picker_ready,
        create: create_controls,
        files: files.content,
        history: rsx! { Conversation { display: conversation, question_navigation: Some(navigation), visible_stream: Some(visible_stream), older_asks, older_failed, fill_parent: true, can_fork: !readonly, can_clear_queue: !readonly, on_intent: on_conversation, copy_feedback, on_copy, integration_embeds: Some(integration_embeds) } },
        composer: rsx! {
            if let Some(error) = error { p { class: "cv-muted", role: "alert", "{error}" } }
            if removing { p { role: "status", "Removing queued message…" } }
            if repair_failed {
                ActionButton { label: "Retry history refresh", onclick: move |_| repair.retry() }
            }
            if let Some(error) = inbox_error {
                p { role: "alert", "{error}" }
                ActionButton { label: "Refresh queue", onclick: move |_| { retry_history.retry += 1; } }
            }
            if let Some(error) = ask_error { p { role: "alert", class: "cv-muted", "{error}" } }
            if let Some(error) = agent_error {
                AgentErrorNotice { error, on_retry: move |_| {
                    // The shared route owns the Loadout guard, confirmation and pending state.
                    if let Some(agent_id) = retry_target.clone() {
                        file_navigation.peek().call(ShellIntent::AgentAction { agent_id, action: AgentAction::Retry });
                    }
                } }
            }
            Composer { display, request_tab: Some(request_tab), commands, ask_available, command_target, submit_disabled, placeholder: if selected.is_none() { "What will you build next?" } else { "Message…" }, on_intent: on_composer, on_attachments }
            if let Some(display) = picker { ModelPicker { display, on_intent: on_pick } }
        },
        overlays: rsx! {
            {controls.overlays}
            if let Some(question) = secure { SecureForm { key: "{session_revision}-{question.callback_id}", question, answers: AnswersProps(answers) } }
            if let Some(attachment) = preview_display { AttachmentPreview { id: "production-file-preview", attachment, on_close: move |_| preview.set(None) } }
        },
        phase: if selected.is_none() {
            StartPhase::Start
        } else {
            StartPhase::Chat
        },
        operation: match operation {
            Operation::Ready => StartOperation::Ready,
            Operation::Creating => StartOperation::Creating,
            Operation::CreateFailed => StartOperation::CreateFailed,
            Operation::Sending => StartOperation::Sending,
            Operation::SendFailed => StartOperation::SendFailed,
        },
        needs_you,
        on_shell_intent,
        request_composer_focus,
    }
}

fn local_id(id: &str) -> Option<usize> {
    id.strip_prefix("draft-")?.parse().ok()
}
fn find_attachment(history: &history::History, id: &str) -> Option<AttachmentDisplay> {
    let path = id.strip_prefix("file:")?;
    history
        .files
        .peek()
        .files
        .iter()
        .find(|file| file.filename == path)
        .map(|file| projection::uploaded_attachment(&file.filename, &file.mime_type))
        .or_else(|| {
            history
                .view
                .peek()
                .inbox
                .iter()
                .flat_map(|message| &message.attachments)
                .find(|attachment| attachment.as_str() == path)
                .map(|path| projection::uploaded_attachment(path, ""))
        })
}
fn open_file(path: &str) {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window() {
        let _ = window.open_with_url_and_target(&crate::helpers::files::upload_url(path), "_blank");
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = path;
}
fn focus_composer() {
    focus_request("production-composer-text");
}
fn focus_request(id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::{closure::Closure, JsCast};
        let id = id.to_owned();
        let callback = Closure::once(move || {
            if let Some(element) = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.get_element_by_id(&id))
                .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
            {
                element.scroll_into_view_with_bool(false);
                let _ = element.focus();
            }
        });
        if let Some(window) = web_sys::window() {
            let _ = window.request_animation_frame(callback.as_ref().unchecked_ref());
        }
        callback.forget();
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

fn submit_and_follow(mut view: Signal<history::View>, submit: impl FnOnce() -> bool) {
    if submit() {
        view.write().follow_latest();
    }
}

#[cfg(test)]
mod submit_follow_tests {
    use super::*;

    fn run(accepted: bool) -> (Option<bool>, usize) {
        #[component]
        fn Root(accepted: bool) -> Element {
            let view = use_signal(|| {
                let mut view = history::View::default();
                view.id = "a".into();
                view.unseen = 2;
                view.following.insert("a".into(), false);
                view
            });
            submit_and_follow(view, || accepted);
            let view = view.peek();
            let out = format!("{:?}|{}", view.following.get("a"), view.unseen);
            rsx! { "{out}" }
        }
        let mut dom = VirtualDom::new_with_props(Root, RootProps { accepted });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        let (following, unseen) = html.split_once('|').unwrap();
        (
            match following {
                "Some(true)" => Some(true),
                "Some(false)" => Some(false),
                _ => None,
            },
            unseen.parse().unwrap(),
        )
    }

    #[test]
    fn accepted_submit_follows_latest_and_rejected_does_not() {
        assert_eq!(run(true), (Some(true), 0));
        assert_eq!(run(false), (Some(false), 2));
    }
}
