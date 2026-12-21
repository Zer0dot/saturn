use super::{actions::Actions, history::History, projection};
use crate::models::{FileRef, HistoryEntry, ToastKind, ToastState};
use dioxus::prelude::*;
use saturn_app_client::{surfaces::conversation::*, ui::ActionButton};

pub(super) struct Files {
    pub on_jump: EventHandler<FileRef>,
    pub content: Element,
}

const SOURCE_AGENT_GONE: &str =
    "The source agent is no longer available. You can still download the file.";
const SOURCE_MESSAGE_GONE: &str =
    "The file's source message is no longer in the available history.";

pub(super) fn use_files(
    actions: Actions,
    history: History,
    on_intent: EventHandler<ConversationIntent>,
    on_navigate: Signal<EventHandler<saturn_app_client::surfaces::shell::ShellIntent>>,
) -> Files {
    let mut session = use_signal(|| actions.flow.peek().session.clone());
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut jump = use_signal(|| None::<FileRef>);
    let current = actions.flow.read().session.clone();
    if *session.peek() != current {
        jump.set(None);
        session.set(current);
    }
    let mut generation = use_signal(|| 0_u64);
    let expected_session = actions.flow.peek().session.clone();
    let jump_session = expected_session.clone();
    let on_jump = use_callback(move |file: FileRef| {
        if !source_available(actions, &jump_session, toasts, &file) {
            return;
        }
        generation += 1;
        jump.set(Some(file));
    });
    let mut files = history.files.read().files.clone();
    files.sort_by(|a, b| {
        b.created_at
            .total_cmp(&a.created_at)
            .then_with(|| a.filename.cmp(&b.filename))
    });
    let mut jump_history = history.clone();
    use_effect(move || {
        let target = jump.read().clone();
        let selected = actions.ui.read().selected_node.clone();
        let current_session = actions.flow.read().session.clone();
        if target
            .as_ref()
            .is_some_and(|file| selected.as_deref() != Some(&file.agent_id))
            || current_session != *session.peek()
        {
            generation += 1;
            jump.set(None);
            return;
        }
        let view = jump_history.view.read();
        let Some(file) = target.filter(|file| file.agent_id == view.id) else {
            return;
        };
        if !view.loaded || view.loading || view.older {
            return;
        }
        let agent = file.agent_id.clone();
        let entry = find_origin(&view.snapshot.entries, &file).map(projection::stable_id);
        let older = !view.snapshot.all_loaded;
        drop(view);
        if let Some(entry) = entry {
            jump_history
                .view
                .write()
                .following
                .insert(agent.clone(), false);
            jump.set(None);
            let expected = current_session;
            let ticket = *generation.peek();
            spawn(async move {
                gloo_timers::future::TimeoutFuture::new(0).await;
                if actions.session_current(&expected)
                    && generation
                        .try_peek()
                        .is_ok_and(|current| *current == ticket)
                    && actions
                        .ui
                        .try_peek()
                        .is_ok_and(|ui| ui.selected_node.as_deref() == Some(&agent))
                {
                    scroll_origin(&agent, &entry);
                }
            });
        } else if older && jump_history.view.peek().error.is_none() {
            jump_history.clone().older();
        } else {
            jump.set(None);
            toasts.write().push(ToastKind::Info, SOURCE_MESSAGE_GONE);
        }
    });
    Files {
        on_jump,
        content: rsx! {
            section { id:"settings-files", class:"settings-section production-files",
                p { "Files seen in loaded conversations. Load older messages to discover earlier files." }
                if files.is_empty() { p { "No files received yet." } }
                for file in files {
                    FileRow { key:"{file.agent_id}:{file.filename}", file, actions,
                        on_intent,
                        on_jump: {
                            let expected_session = expected_session.clone();
                            move |file: FileRef| {
                                if !source_available(actions, &expected_session, toasts, &file) { return; }
                                on_navigate.peek().call(saturn_app_client::surfaces::shell::ShellIntent::FilesGoToMessage {
                                    agent_id:file.agent_id, filename:file.filename,
                                    mime_type:file.mime_type, created_at:file.created_at,
                                });
                            }
                        }
                    }
                }
            }
        },
    }
}

fn source_available(
    actions: Actions,
    session: &super::flow::Session,
    mut toasts: Signal<ToastState>,
    file: &FileRef,
) -> bool {
    if !actions.session_current(session) {
        return false;
    }
    let present = actions.graph.peek().nodes.contains_key(&file.agent_id);
    if !present {
        toasts.write().push(ToastKind::Info, SOURCE_AGENT_GONE);
    }
    present
}

fn find_origin<'a>(rows: &'a [HistoryEntry], file: &FileRef) -> Option<&'a HistoryEntry> {
    rows.iter().find(|row| {
        row.created_at == file.created_at
            && crate::helpers::files::parse_file_refs(row, &file.agent_id)
                .iter()
                .any(|candidate| candidate.filename == file.filename)
    })
}

#[component]
fn FileRow(
    file: FileRef,
    actions: Actions,
    on_intent: EventHandler<ConversationIntent>,
    on_jump: EventHandler<FileRef>,
) -> Element {
    let title = actions
        .graph
        .read()
        .nodes
        .get(&file.agent_id)
        .map(|node| node.title.clone())
        .unwrap_or_else(|| file.agent_id.clone());
    let attachment = projection::uploaded_attachment(&file.filename, &file.mime_type);
    let preview_id = attachment.id.clone();
    let download_id = attachment.id.clone();
    rsx! {
        section { class:"production-file-row",
            p { strong { "{attachment.name}" } " · {file.mime_type} · {title}" }
            if attachment.image_src.is_some() {
                ActionButton { label:"Preview", onclick: move |_| on_intent.call(ConversationIntent::PreviewAttachment(preview_id.clone())) }
            }
            ActionButton { label:"Download", onclick: move |_| on_intent.call(ConversationIntent::DownloadAttachment(download_id.clone())) }
            ActionButton { label:"Go to message", onclick: move |_| on_jump.call(file.clone()) }
        }
    }
}

fn scroll_origin(agent: &str, entry: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let Some(history) = document.get_element_by_id(&format!("production-history-{agent}"))
        else {
            return;
        };
        let Ok(entries) = history.query_selector_all("[data-entry-id]") else {
            return;
        };
        use wasm_bindgen::JsCast;
        for index in 0..entries.length() {
            let Some(element) = entries
                .item(index)
                .and_then(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
            else {
                continue;
            };
            let id = element.get_attribute("data-entry-id").unwrap_or_default();
            if id == entry || id.starts_with(&format!("activity-{entry}-")) {
                element.scroll_into_view_with_bool(false);
                let _ = element.set_attribute("tabindex", "-1");
                let _ = element.focus();
                break;
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (agent, entry);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origin_matches_full_precision_timestamp_and_filename() {
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"Assistant","created_at":10.1,"seq":1,"content":"first"},
            {"role":"Assistant","created_at":10.2,"seq":2,"content":[{"Text":"[File: unknown.txt (text/plain)]"}]},
            {"role":"Assistant","content":[{"Text":"[File: other.png (image/png)]"}],"created_at":1,"seq":3},
            {"role":"Assistant","content":[{"Text":"[File: wanted.png (image/png)]"}],"created_at":1,"seq":4}
        ]))
        .unwrap();
        for (filename, mime_type, created_at, seq) in [
            ("unknown.txt", "text/plain", 10.2, Some(2)),
            ("unknown.txt", "text/plain", 10.3, None),
            ("wanted.png", "image/png", 1.0, Some(4)),
        ] {
            let file = FileRef {
                filename: filename.into(),
                mime_type: mime_type.into(),
                agent_id: "agent".into(),
                created_at,
            };
            let origin = find_origin(&rows, &file).and_then(|row| row.seq);
            assert_eq!(origin, seq, "{filename} at {created_at}");
        }
    }
}
