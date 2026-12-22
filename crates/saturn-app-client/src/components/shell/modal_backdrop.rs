use dioxus::prelude::*;

use crate::helpers::hooks::use_window_listener;

const DEFAULT_BACKDROP_CLASS: &str =
    "fixed inset-0 z-50 flex items-center justify-center bg-black/60";

/// Full-viewport backdrop that closes on empty-area click or Esc. The inner
/// wrapper stops propagation so panel clicks don't bubble to the backdrop.
/// Panel styling (rounded corners, padding, max-width) belongs to `children`.
#[component]
pub fn ModalBackdrop(
    on_close: EventHandler<()>,
    children: Element,
    backdrop_class: Option<String>,
) -> Element {
    let class = backdrop_class.unwrap_or_else(|| DEFAULT_BACKDROP_CLASS.to_string());

    use_window_listener("keydown", move |event: web_sys::KeyboardEvent| {
        if event.key() == "Escape" {
            on_close.call(());
        }
    });

    rsx! {
        div {
            class: "{class}",
            onclick: move |_| on_close.call(()),
            div {
                class: "contents",
                onclick: move |evt| evt.stop_propagation(),
                {children}
            }
        }
    }
}

/// Confirms a destructive action. While `busy`, dismissal is blocked so the
/// modal can't unmount mid-call; the parent closes it afterwards.
#[component]
pub fn ConfirmModal(
    title: &'static str,
    action: &'static str,
    busy_label: &'static str,
    busy: Signal<bool>,
    on_close: EventHandler<()>,
    on_confirm: EventHandler<()>,
    children: Element,
) -> Element {
    rsx! {
        ModalBackdrop {
            on_close: move |_| {
                if !busy() {
                    on_close.call(());
                }
            },
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg p-5 max-w-md w-full mx-4 shadow-xl",
                h3 {
                    class: "text-base font-bold text-white mb-2",
                    "{title}"
                }
                {children}
                div {
                    class: "flex justify-end gap-2",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-700 hover:bg-gray-600 text-white rounded disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: busy(),
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-red-700 hover:bg-red-600 text-white rounded font-medium disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: busy(),
                        onclick: move |_| {
                            if !busy() {
                                on_confirm.call(());
                            }
                        },
                        if busy() {
                            span { class: "inline-block animate-spin mr-1", "⟳" }
                            "{busy_label}"
                        } else {
                            "{action}"
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_modal_disables_both_buttons_and_relabels_only_while_busy() {
        fn root(busy: bool) -> Element {
            let busy = use_signal(|| busy);
            rsx! {
                ConfirmModal { title: "Stop?", action: "Stop now", busy_label: "Stopping", busy,
                    on_close: |_| {}, on_confirm: |_| {}, "Body" }
            }
        }
        for (busy, shown, hidden, disabled) in [
            (false, "Stop now", "Stopping", 0),
            (true, "Stopping", "Stop now", 2),
        ] {
            let mut dom = VirtualDom::new_with_props(root, busy);
            dom.rebuild_in_place();
            let html = dioxus_ssr::render(&dom);
            assert_eq!(html.matches("disabled=true").count(), disabled, "{html}");
            assert!(html.contains(shown) && !html.contains(hidden), "{html}");
        }
    }
}
