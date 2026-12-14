use super::markdown::CopyButton;
use crate::canvas::{encode_path_segment, ApiBase};
use dioxus::prelude::*;

pub fn text_attachment(path: &str, message_seq: Option<i64>) -> Option<Element> {
    let name = path.rsplit('/').next()?;
    if !name.rsplit_once('.')?.1.eq_ignore_ascii_case("txt") {
        return None;
    }
    let mut url = format!("{ApiBase}/files/{}", encode_path_segment(name));
    if let Some(seq) = message_seq {
        url.push_str(&format!("?v={seq}"));
    }
    // Key the disclosure and in-flight request together when a row is reused.
    Some(rsx! {
        for src in [url] {
            TextAttachment { key: "{src}", src: src.clone(), name: name.to_owned() }
        }
    })
}

async fn load(src: String) -> Option<String> {
    let response = gloo_net::http::Request::get(&src)
        .cache(web_sys::RequestCache::NoStore)
        .send()
        .await
        .ok()?;
    if !response.ok()
        || !response
            .headers()
            .get("content-type")?
            .starts_with("text/plain")
    {
        return None;
    }
    String::from_utf8(response.binary().await.ok()?).ok()
}

enum Preview {
    Closed,
    Loading(dioxus::core::Task),
    Failed,
    Ready(String),
}

#[component]
fn TextAttachment(src: String, name: String) -> Element {
    let mut preview = use_signal(|| Preview::Closed);
    let url = src.clone();
    let open = use_callback(move |()| {
        let url = url.clone();
        let task = spawn(async move {
            let result = load(url).await.map_or(Preview::Failed, Preview::Ready);
            preview.set(result);
        });
        preview.set(Preview::Loading(task));
    });
    let state = preview.read();
    let expanded = !matches!(*state, Preview::Closed);
    rsx! {
        span { class: "block my-1 max-w-full rounded bg-gray-950 border border-gray-700 overflow-hidden text-xs text-gray-400",
            onclick: move |evt| evt.stop_propagation(),
            onmousedown: move |evt| evt.stop_propagation(),
            span { class: "flex items-center gap-2 px-2 py-1",
                button { r#type: "button", class: "flex flex-1 min-w-0 items-center gap-2 font-mono hover:text-gray-200",
                    aria_expanded: "{expanded}", aria_label: "Preview {name}", title: "{name}",
                    onclick: move |_| {
                        if expanded {
                            if let Preview::Loading(task) = preview.replace(Preview::Closed) {
                                task.cancel();
                            }
                        } else {
                            open.call(());
                        }
                    },
                    span { aria_hidden: "true", if expanded { "▾" } else { "▸" } }
                    span { class: "truncate", "{name}" }
                }
                if let Preview::Ready(text) = &*state {
                    CopyButton { code: text.clone(), label: "Copy text" }
                }
                a { href: src, download: name.clone(), aria_label: "Download {name}", class: "hover:text-gray-200", "Download" }
            }
            match &*state {
                Preview::Closed => rsx! {},
                Preview::Loading(_) => rsx! { span { class: "block p-2", role: "status", "Loading…" } },
                Preview::Failed => rsx! {
                    button { r#type: "button", class: "p-2 hover:text-gray-200", onclick: move |_| open.call(()), "Preview unavailable — retry" }
                },
                Preview::Ready(text) => rsx! {
                    code { class: "block max-h-80 overflow-auto overscroll-contain border-t border-gray-700 p-2 font-mono text-gray-300 whitespace-pre-wrap break-words", "{text}" }
                },
            }
        }
    }
}
