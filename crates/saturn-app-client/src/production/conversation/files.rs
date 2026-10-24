use super::{actions::Actions, history::History, projection};
use crate::models::{FileRef, HistoryEntry};
use dioxus::prelude::*;
use saturn_app_client::{
    surfaces::conversation::*,
    ui::{ActionButton, DialogFrame},
};

pub(super) struct Files {
    pub open: EventHandler<()>,
    pub overlays: Element,
}

pub(super) fn use_files(
    actions: Actions,
    history: History,
    on_intent: EventHandler<ConversationIntent>,
) -> Files {
    let mut opened = use_signal(|| false);
    let mut session = use_signal(|| actions.flow.peek().session.clone());
    let mut notice = use_signal(|| None::<String>);
    let mut jump = use_signal(|| None::<FileRef>);
    let current = actions.flow.read().session.clone();
    if *session.peek() != current {
        opened.set(false);
        notice.set(None);
        jump.set(None);
        session.set(current);
    }
    let open = use_callback(move |_| opened.set(true));
    let mut files = history.files.read().files.clone();
    files.sort_by(|a, b| {
        b.created_at
            .total_cmp(&a.created_at)
            .then_with(|| a.filename.cmp(&b.filename))
    });
    let mut jump_history = history.clone();
    use_effect(move || {
        let target = jump.read().clone();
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
            let ui = actions.ui;
            spawn(async move {
                gloo_timers::future::TimeoutFuture::new(0).await;
                if ui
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
            notice.set(Some(
                "The file's source message is no longer in the available history.".into(),
            ));
        }
    });
    Files {
        open,
        overlays: rsx! {
            if opened() {
                DialogFrame { id:"production-files", title:"Files", on_close: move |_| opened.set(false),
                    p { "Files seen in loaded conversations. Load older messages to discover earlier files." }
                    if let Some(message) = notice() { p { role:"status", "{message}" } }
                    if files.is_empty() { p { "No files received yet." } }
                    for file in files {
                        FileRow { key:"{file.agent_id}:{file.filename}", file, actions,
                            on_intent: move |intent| {
                            if matches!(intent, ConversationIntent::PreviewAttachment(_)) { opened.set(false); }
                            on_intent.call(intent);
                        }, on_jump: move |file: FileRef| {
                                if !actions.graph.peek().nodes.contains_key(&file.agent_id) {
                                    notice.set(Some("The source agent is no longer available. You can still download the file.".into()));
                                    return;
                                }
                                let mut ui = actions.ui;
                                ui.write().selected_node = Some(file.agent_id.clone());
                                jump.set(Some(file));
                                opened.set(false);
                            }
                        }
                    }
                }
            }
        },
    }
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
mod timestamp_tests {
    use super::*;
    #[test]
    fn origin_timestamp_uses_full_precision_not_same_second_neighbor() {
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"Assistant","created_at":10.1,"seq":1,"content":"first"},
            {"role":"Assistant","created_at":10.2,"seq":2,"content":[{"Text":"[File: unknown.txt (text/plain)]"}]}
        ]))
        .unwrap();
        let file = FileRef {
            filename: "unknown.txt".into(),
            mime_type: "text/plain".into(),
            agent_id: "agent".into(),
            created_at: 10.2,
        };
        assert_eq!(find_origin(&rows, &file).unwrap().seq, Some(2));
        assert!(find_origin(
            &rows,
            &FileRef {
                created_at: 10.3,
                ..file
            }
        )
        .is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_second_file_origins_match_the_file_not_the_first_timestamp() {
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"Assistant","content":[{"Text":"[File: other.png (image/png)]"}],"created_at":1,"seq":1},
            {"role":"Assistant","content":[{"Text":"[File: wanted.png (image/png)]"}],"created_at":1,"seq":2}
        ])).unwrap();
        let file = FileRef {
            filename: "wanted.png".into(),
            mime_type: "image/png".into(),
            agent_id: "agent".into(),
            created_at: 1.0,
        };
        assert_eq!(find_origin(&rows, &file).unwrap().seq, Some(2));
    }
}
