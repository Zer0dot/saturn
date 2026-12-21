pub mod embeds;
pub mod http_form;
pub mod mcp_form;
pub mod row_menu;
pub mod schedule_form;
pub mod slack;
pub mod watcher_form;

use dioxus::prelude::*;

use crate::components::shell::settings_modal::save_flow::confirm;
use crate::components::shell::ModalBackdrop;
use crate::helpers::hooks::{call_if_mounted, use_mounted};
use crate::models::{IntegrationsState, ToastKind, ToastState};
use crate::net::api;

/// Shared shell for the read-only integration detail modals. `noun` names
/// the integration in the remove confirm; `hint` is the footer.
#[component]
pub fn DetailModal(
    title: String,
    badge_text: &'static str,
    badge_class: &'static str,
    header_truncate: bool,
    agent_id: String,
    integration_id: String,
    noun: &'static str,
    removed_toast: &'static str,
    hint: &'static str,
    on_close: EventHandler<()>,
    children: Element,
) -> Element {
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mounted = use_mounted();

    let title_remove = title.clone();
    let on_remove = move |_| {
        if !confirm(&format!(
            "Remove {noun} \u{201C}{title_remove}\u{201D}? This cannot be undone."
        )) {
            return;
        }
        let aid = agent_id.clone();
        let id = integration_id.clone();
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_integration(&aid, &id).await {
                Ok(()) => {
                    let mut s = integrations.write();
                    s.forget(&id);
                    s.invalidate_agent(&aid);
                    drop(s);
                    toasts.write().push(ToastKind::Success, removed_toast);
                    call_if_mounted(&mounted, on_close, ());
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Remove failed: {e}"));
                }
            }
        });
    };

    let (header_row_class, badge_base, title_class, close_class) = if header_truncate {
        (
            "flex items-center gap-2 min-w-0",
            "shrink-0 px-1.5 py-0.5 rounded text-[10px] uppercase",
            "text-sm font-medium text-gray-100 truncate",
            "shrink-0 text-gray-500 hover:text-gray-300 text-lg leading-none ml-2",
        )
    } else {
        (
            "flex items-center gap-2",
            "px-1.5 py-0.5 rounded text-[10px] uppercase",
            "text-sm font-medium text-gray-100",
            "text-gray-500 hover:text-gray-300 text-lg leading-none",
        )
    };

    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: None,
            div {
                class: "relative shadow-2xl w-[480px] max-h-[80vh] overflow-y-auto",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                onclick: move |evt| evt.stop_propagation(),
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }

                div {
                    class: "flex items-center justify-between px-4 py-3 border-b border-gray-800",
                    div {
                        class: "{header_row_class}",
                        span {
                            class: "{badge_base} {badge_class}",
                            "{badge_text}"
                        }
                        div { class: "{title_class}", "{title}" }
                    }
                    button {
                        class: "{close_class}",
                        onclick: move |_| on_close.call(()),
                        "\u{00D7}"
                    }
                }

                {children}

                div {
                    class: "px-4 py-2 border-t border-gray-800 bg-gray-950/50",
                    div { class: "text-[10px] text-gray-500 leading-relaxed", "{hint}" }
                }

                div {
                    class: "flex items-center justify-end gap-2 px-4 py-3 border-t border-gray-800",
                    button {
                        class: "text-[11px] px-3 py-1 text-gray-400 hover:text-gray-200",
                        onclick: move |_| on_close.call(()),
                        "Close"
                    }
                    button {
                        class: "text-[11px] px-3 py-1 bg-red-600 hover:bg-red-500 text-white rounded",
                        onclick: on_remove,
                        "Remove"
                    }
                }
            }
        }
    }
}

#[component]
pub fn DetailField(#[props(into)] label: String, children: Element) -> Element {
    rsx! {
        div {
            div {
                class: "text-[10px] uppercase tracking-wider text-gray-500 font-semibold mb-0.5",
                "{label}"
            }
            {children}
        }
    }
}

async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let navigator = window.navigator();
    if !js_sys::Reflect::has(navigator.as_ref(), &"clipboard".into()).unwrap_or(false) {
        return false;
    }
    wasm_bindgen_futures::JsFuture::from(navigator.clipboard().write_text(text))
        .await
        .is_ok()
}
